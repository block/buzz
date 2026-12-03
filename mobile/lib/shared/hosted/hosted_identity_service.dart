import 'dart:convert';

import 'package:nostr/nostr.dart' as nostr;

import 'account_identity_store.dart';
import 'builderlab_account.dart';
import 'device_identity_source.dart';

enum HostedIdentityState {
  ready,
  needsSelection,
  needsConsent,
  needsSetup,
  needsBinding,
  needsBackup,
  mismatch,
  recoveryBlocked,
  needsAuthoritativeAbsence,
}

class HostedIdentityResult {
  const HostedIdentityResult(
    this.state, {
    this.pubkey,
    this.choices = const [],
    this.canCreate = false,
    this.generated = false,
  });
  final HostedIdentityState state;
  final String? pubkey;
  final bool canCreate;

  /// True only when this resolution confirmed generating the key itself.
  final bool generated;
  final List<DeviceIdentityChoice> choices;
}

/// Resolves identity safely. Generation requires a separately verified
/// complete absence contract and explicit legacy-key reconciliation; neither a
/// failed recovery nor an unbound account proves there is no prior identity.
class HostedIdentityService {
  HostedIdentityService({
    required this.account,
    required this.store,
    DeviceIdentitySource? deviceIdentities,
  }) : deviceIdentities = deviceIdentities ?? DeviceIdentitySource();

  final DeviceIdentitySource deviceIdentities;
  final BuilderlabAccountClient account;
  final AccountIdentityStore store;

  /// [canAdopt] may require consent before a local key occupies the account slot.
  /// Cloud recovery already has a receipt and does not export a local secret.
  /// [refused] keys were refused binding to this unbound account: they are
  /// neither offered nor recovered, and their backups no longer stand in the
  /// way of a new identity.
  Future<HostedIdentityResult> resolve({
    bool Function()? isCurrent,
    String? selectedPubkey,
    bool createNew = false,
    Set<String> offered = const {},
    String? importNsec,
    bool Function(String pubkey)? canAdopt,
  }) => _resolve(
    isCurrent,
    selectedPubkey,
    createNew,
    offered,
    importNsec,
    canAdopt,
  );

  Future<HostedIdentityResult> _resolve(
    bool Function()? isCurrent,
    String? selectedPubkey,
    bool createNew,
    Set<String> offered,
    String? importNsec,
    bool Function(String pubkey)? canAdopt,
  ) async {
    void checkCurrent() {
      if (isCurrent != null && !isCurrent()) throw AccountFailure.unavailable;
    }

    checkCurrent();
    final subject = account.account?.subject;
    if (subject == null) throw AccountFailure.signedOut;
    final store = this.store.forSubject(subject);
    final local = await store.read();
    final response = await account.currentIdentity();
    _sameAccount(subject);
    if (response['error'] != null) throw AccountFailure.invalidResponse;
    final identity = response['identity'];
    final String? bound;
    if (identity == null) {
      bound = null; // The current API omits the optional unbound identity.
    } else if (identity is Map<String, dynamic>) {
      bound = _pubkey(identity['pubkey_hex']);
    } else {
      throw AccountFailure.invalidResponse;
    }
    if (local != null && bound != null && importNsec == null) {
      return _result(local, bound, subject);
    }
    // Refusals only matter while the account has no binding.
    final refused = bound == null
        ? await store.refusedKeys()
        : const <String>{};

    final status = await account.post('/v1/buzz/nsec-backups/status', {});
    _sameAccount(subject);
    checkCurrent();
    final listed = status['backup_nostr_pubkeys'];
    if (status['error'] != null || listed is! List) {
      throw AccountFailure.invalidResponse;
    }
    final statusBound = status['current_nostr_pubkey'] == null
        ? null
        : _pubkey(status['current_nostr_pubkey']);
    final listedKeys = listed.map(_pubkey).toSet();
    if (statusBound != bound) throw AccountFailure.invalidResponse;
    // A binding is authoritative; without one, a refused key's backup can
    // never become this account's identity.
    final statusKeys = bound == null
        ? listedKeys.difference(refused)
        : listedKeys;
    if (importNsec != null) {
      final pubkey = AccountIdentityStore.publicKeyForNsec(importNsec);
      // A backup arriving while setup is open must use normal recovery, which
      // records the selected backup receipt before adopting its identity.
      if (bound == null && statusKeys.isNotEmpty) {
        throw AccountFailure.unavailable;
      }
      if (bound != null && bound != pubkey) {
        throw AccountIdentityFailure.mismatch;
      }
      if (canAdopt != null && !canAdopt(pubkey)) {
        return HostedIdentityResult(
          HostedIdentityState.needsConsent,
          pubkey: pubkey,
        );
      }
      final imported = await store.create(
        importNsec,
        checkCurrent: () {
          _sameAccount(subject);
          checkCurrent();
        },
      );
      return _result(imported, bound, subject);
    }
    if (local != null) {
      // A previously chosen recovery key may still await binding after a
      // restart. Its account-scoped receipt and current backup listing preserve
      // that choice even when the account also retains older identities.
      // Checked against the unfiltered listing: a saved key refused since
      // its choice is still this account's selection, not a mismatch.
      final confirmedSelection =
          listedKeys.contains(local.pubkey) &&
          local.hasBackupFor(
            backend: BuilderlabAccountClient.origin.origin,
            subject: subject,
          );
      if (statusKeys.any((key) => key != local.pubkey) && !confirmedSelection) {
        return const HostedIdentityResult(HostedIdentityState.mismatch);
      }
      return _result(local, bound, subject);
    }
    final device = await deviceIdentities.choices();
    final savedAccounts = await store.identities();
    final choices = [
      ...device,
      for (final saved in savedAccounts)
        if (!device.any((item) => item.pubkey == saved.pubkey))
          DeviceIdentityChoice(saved.pubkey, 'Saved identity'),
    ].where((item) => bound != null || !refused.contains(item.pubkey)).toList();
    _sameAccount(subject);
    checkCurrent();
    // The authoritative bound key already on this device needs no remote
    // decryption, even when the account retains backups of older identities.
    final matchingDevice =
        bound != null && choices.any((item) => item.pubkey == bound);
    // An unclaimed account may keep its saved keys and start a new identity.
    final unclaimed = statusKeys.isEmpty && bound == null;
    if ((unclaimed && !createNew) || matchingDevice) {
      final eligible = choices
          .where((item) => bound == null || item.pubkey == bound)
          .toList();
      if (eligible.isNotEmpty) {
        final chosen =
            selectedPubkey ??
            (bound != null && eligible.length == 1
                ? eligible.single.pubkey
                : null);
        if (!eligible.any((item) => item.pubkey == chosen)) {
          return HostedIdentityResult(
            HostedIdentityState.needsSelection,
            choices: eligible,
            canCreate: unclaimed,
          );
        }
        if (canAdopt != null && !canAdopt(chosen!)) {
          return HostedIdentityResult(
            HostedIdentityState.needsConsent,
            pubkey: chosen,
          );
        }
        void checkSelection() {
          _sameAccount(subject);
          checkCurrent();
        }

        final saved = device.any((item) => item.pubkey == chosen)
            ? await deviceIdentities.adopt(
                chosen!,
                store,
                checkCurrent: checkSelection,
              )
            : await store.adoptSaved(chosen!, checkCurrent: checkSelection);
        return _result(saved, bound, subject);
      }
    }
    // Backups for other identities cannot recover the account-bound key.
    // Offer the same explicit import as an account with no backups.
    if (bound != null && !statusKeys.contains(bound) && !matchingDevice) {
      return HostedIdentityResult(
        HostedIdentityState.needsSetup,
        pubkey: bound,
      );
    }
    if (statusBound == null && statusKeys.isEmpty) {
      if (!createNew) {
        return const HostedIdentityResult(
          HostedIdentityState.needsSetup,
          canCreate: true,
        );
      }
      var generatedNow = false;
      final generated = await store.generateIfAbsent(
        onGenerated: () => generatedNow = true,
        authorize: () async {
          _sameAccount(subject);
          checkCurrent();
          // Every device key must have been offered beside creation, so a
          // new identity never silently passes over an unseen prior one.
          final reconciled = (await deviceIdentities.choices()).every(
            (item) =>
                offered.contains(item.pubkey) || refused.contains(item.pubkey),
          );
          _sameAccount(subject);
          checkCurrent();
          return reconciled;
        },
      );
      _sameAccount(subject);
      checkCurrent();
      return generated == null
          ? const HostedIdentityResult(
              HostedIdentityState.needsAuthoritativeAbsence,
            )
          : _result(generated, bound, subject, generated: generatedNow);
    }

    final recovered = await account.post('/v1/buzz/nsec-backups/recovery', {});
    _sameAccount(subject);
    final candidates = openRecoveredBackups(recovered)
      ?..removeWhere((pubkey, _) => bound == null && refused.contains(pubkey));
    if (candidates == null) {
      return const HostedIdentityResult(HostedIdentityState.recoveryBlocked);
    }
    if (candidates.isEmpty) {
      return HostedIdentityResult(
        bound == null
            ? HostedIdentityState.needsAuthoritativeAbsence
            : HostedIdentityState.recoveryBlocked,
      );
    }
    if (bound == null &&
        (statusKeys.length != candidates.length ||
            !statusKeys.every(candidates.containsKey))) {
      return const HostedIdentityResult(HostedIdentityState.recoveryBlocked);
    }
    // An account binding is authoritative even when older backups contain
    // other keys. Without a binding, distinct keys require an explicit choice;
    // never let response ordering choose the user's identity.
    final chosen =
        bound ??
        selectedPubkey ??
        (candidates.length == 1 ? candidates.keys.single : null);
    final candidate = candidates[chosen];
    if (candidate == null) {
      if (bound != null) {
        return const HostedIdentityResult(HostedIdentityState.mismatch);
      }
      return HostedIdentityResult(
        HostedIdentityState.needsSelection,
        choices: [
          for (final pubkey in candidates.keys)
            DeviceIdentityChoice(
              pubkey,
              'Use Builderlab identity',
              fromCloud: true,
            ),
        ],
      );
    }
    if (device.isNotEmpty &&
        !device.any((item) => item.pubkey == candidate.keys.public) &&
        selectedPubkey != candidate.keys.public) {
      return HostedIdentityResult(
        HostedIdentityState.needsSelection,
        choices: [
          DeviceIdentityChoice(
            candidate.keys.public,
            'Use Builderlab identity',
            fromCloud: true,
          ),
        ],
      );
    }
    _sameAccount(subject);
    checkCurrent();
    final saved = await store.create(
      candidate.keys.nsec,
      checkCurrent: () {
        _sameAccount(subject);
        checkCurrent();
      },
      recoveredBackup: BackupReceipt(
        backend: BuilderlabAccountClient.origin.origin,
        subject: subject,
        pubkey: candidate.keys.public,
        backupId: candidate.backupId,
      ),
    );
    _sameAccount(subject);
    checkCurrent();
    return _result(saved, bound, subject);
  }

  /// Durably record that the account service refused to bind [pubkey] to
  /// [subject], before any release acts on that refusal.
  Future<void> recordRefused(String pubkey, {required String subject}) async {
    _sameAccount(subject);
    await store.forSubject(subject).recordRefused(pubkey);
  }

  /// After a definitive binding rejection of [pubkey], release this account's
  /// copy so the user can choose again. Rechecks that the account is still
  /// unbound, that every backup it lists was refused (unless this key was
  /// backed up), and that the key
  /// survives elsewhere: on this device, or in this account's own backup when
  /// the key was refused. Returns false and keeps the slot otherwise.
  Future<bool> releaseRejected(
    String pubkey, {
    required String subject,
    bool Function()? isCurrent,
  }) async {
    void checkCurrent() {
      if (isCurrent != null && !isCurrent()) throw AccountFailure.unavailable;
    }

    checkCurrent();
    _sameAccount(subject);
    final store = this.store.forSubject(subject);
    final local = await store.read();
    if (local == null) return true;
    final refused = await store.refusedKeys();
    if (local.pubkey != pubkey) return false;
    final backedUp = local.backup != null;
    if (backedUp &&
        (!refused.contains(pubkey) ||
            !local.hasBackupFor(
              backend: BuilderlabAccountClient.origin.origin,
              subject: subject,
            ))) {
      return false;
    }
    final current = await account.currentIdentity();
    _sameAccount(subject);
    if (current['error'] != null) throw AccountFailure.invalidResponse;
    if (current['identity'] != null) return false;
    final status = await account.post('/v1/buzz/nsec-backups/status', {});
    _sameAccount(subject);
    final listed = status['backup_nostr_pubkeys'];
    if (status['error'] != null || listed is! List) {
      throw AccountFailure.invalidResponse;
    }
    final listedKeys = listed.map(_pubkey).toSet();
    // A backed-up refused key may make way for other listed backups, which
    // recovery then offers; an unbacked key only once every backup was
    // refused.
    if (status['current_nostr_pubkey'] != null ||
        (!backedUp && !refused.containsAll(listedKeys))) {
      return false;
    }
    final retainedInCloud = listedKeys.contains(pubkey);
    if (backedUp && !retainedInCloud) return false;
    checkCurrent();
    return store.releaseUnconfirmed(
      pubkey,
      retainedInCloud: retainedInCloud,
      refused: refused.contains(pubkey),
      heldElsewhere: deviceIdentities.holds,
      checkCurrent: () {
        _sameAccount(subject);
        checkCurrent();
      },
    );
  }

  HostedIdentityResult _result(
    AccountIdentitySnapshot local,
    String? bound,
    String subject, {
    bool generated = false,
  }) {
    _sameAccount(subject);
    if (bound != null && bound != local.pubkey) {
      return HostedIdentityResult(
        HostedIdentityState.mismatch,
        pubkey: local.pubkey,
      );
    }
    if (bound == null) {
      return HostedIdentityResult(
        HostedIdentityState.needsBinding,
        pubkey: local.pubkey,
        generated: generated,
      );
    }
    return HostedIdentityResult(
      local.hasBackupFor(
            backend: BuilderlabAccountClient.origin.origin,
            subject: subject,
          )
          ? HostedIdentityState.ready
          : HostedIdentityState.needsBackup,
      pubkey: local.pubkey,
    );
  }

  void _sameAccount(String subject) {
    if (account.account?.subject != subject) {
      throw AccountFailure.differentAccount;
    }
  }

  static String _pubkey(dynamic value) {
    if (value is! String || !RegExp(r'^[a-fA-F0-9]{64}$').hasMatch(value)) {
      throw AccountFailure.invalidResponse;
    }
    return value.toLowerCase();
  }
}

/// A recovered backup's key, derived from its secret, and its backup id.
typedef RecoveredBackup = ({nostr.Keys keys, String backupId});

/// Validates an `/v1/buzz/nsec-backups/recovery` response, keyed by the public
/// key derived from each secret, never by the advertised one. Null when any
/// backup failed to open; throws [AccountFailure.invalidResponse] when the
/// response is malformed, so nothing is stored from a partial result.
Map<String, RecoveredBackup>? openRecoveredBackups(
  Map<String, dynamic> recovered,
) {
  final backups = recovered['backups'];
  final failed = recovered['failed_backup_ids'];
  if (recovered['error'] != null ||
      backups is! List ||
      failed is! List ||
      failed.any((id) => id is! String)) {
    throw AccountFailure.invalidResponse;
  }
  if (failed.isNotEmpty) return null;
  final candidates = <String, RecoveredBackup>{};
  try {
    for (final backup in backups) {
      if (backup is! Map<String, dynamic>) throw const FormatException();
      final secret = backup['secret_key'];
      final backupId = backup['backup_id'];
      if (secret is! String ||
          !RegExp(r'^[A-Za-z0-9_-]{43}$').hasMatch(secret) ||
          backupId is! String ||
          backupId.isEmpty) {
        throw const FormatException();
      }
      final bytes = base64Url.decode(base64Url.normalize(secret));
      if (bytes.length != 32) throw const FormatException();
      final hex = bytes.map((b) => b.toRadixString(16).padLeft(2, '0')).join();
      final keys = AccountIdentityStore.keysForHex(hex);
      if (keys.public !=
          HostedIdentityService._pubkey(backup['nostr_pubkey'])) {
        throw const FormatException();
      }
      candidates.putIfAbsent(
        keys.public,
        () => (keys: keys, backupId: backupId),
      );
    }
  } catch (_) {
    throw AccountFailure.invalidResponse;
  }
  return candidates;
}
