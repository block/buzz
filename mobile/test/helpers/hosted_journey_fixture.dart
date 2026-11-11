import 'package:buzz/shared/hosted/hosted_environment.dart';
import 'package:buzz/features/pairing/pairing_provider.dart';
import 'dart:async';
import 'dart:io';
import 'dart:convert';
import 'package:flutter/services.dart';

import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/invites/invite_join_provider.dart';
import 'package:buzz/features/onboarding/self_hosted_entry_sheet.dart';
import 'package:buzz/features/profile/profile_provider.dart';
import 'package:buzz/hosted_app_gate.dart';
import 'package:buzz/shared/hosted/hosted_flow_provider.dart';
import 'package:buzz/onboarding_app_entry.dart';
import 'package:buzz/shared/auth/auth.dart';
import 'package:buzz/shared/deeplink/pending_deep_link_provider.dart';
import 'package:buzz/shared/hosted/account_identity_store.dart';
import 'package:buzz/shared/hosted/browser_auth.dart';
import 'package:buzz/shared/hosted/builderlab_account.dart';
import 'package:buzz/shared/hosted/hosted_flow.dart';
import 'package:buzz/shared/hosted/hosted_relay_auth.dart';
import 'package:buzz/shared/hosted/organization_sign_in.dart';
import 'package:buzz/shared/relay/media_upload.dart';
import 'package:buzz/shared/relay/relay_provider.dart';
import 'package:buzz/shared/relay/relay_session.dart';
import 'package:buzz/shared/relay/relay_socket.dart';
import 'package:buzz/shared/hosted/self_hosted_entry.dart';
import 'package:buzz/shared/profile/user_profile.dart';
import 'package:flutter/material.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:nostr/nostr.dart' as nostr;

import 'strict_nip_fi_relay.dart';
import 'widget_helpers.dart';
import 'test_assertion.dart';

/// Synthetic REST/relay boundaries with the production flow factory, account,
/// identity, admission, auth and storage. No admission/persistence is simulated.
class HostedJourneyFixture {
  final keys = nostr.Keys('1'.padLeft(64, '0'));
  final secondKeys = nostr.Keys('2'.padLeft(64, '0'));
  AccountIdentityStore get store => AccountIdentityStore(subject: subject);
  final storage = CommunityStorage();
  final identityStorage = JourneyIdentityStorage();
  final requests = <http.Request>[];
  Future<void> Function()? beforeBrowserReturn;
  Future<void> Function()? beforeStatusReturn;
  Future<void> Function()? beforeEnrollmentReturn;
  Future<void> Function()? beforeUploadReturn;
  final probes = <Community>[];
  String? refusedSelfHostedPubkey;
  final profileWrites = <String>[];
  final profileAvatars = <String?>[];
  int avatarUploads = 0;
  final recoveryScopes = <InviteJoinRecoveryScope>[];
  final rows = <Map<String, dynamic>>[];
  final cloudKeys = <nostr.Keys>[];
  HostedFlow? activeFlow;
  HostedFlow get flow => activeFlow!;
  late ProviderContainer container;
  String? bound;

  /// Binding these pubkeys answers [bindStatus]; [challengeStatus] fails the
  /// challenge first.
  final rejectedBindings = <String>{};
  int bindStatus = 422;

  /// The error code a rejected binding's body carries.
  String bindReason = 'pubkey_retired';
  int? challengeStatus;
  int starterFailures = 0;
  final policyResponses = <http.Response>[];
  int browserStarts = 0;
  final browserUrls = <Uri>[];
  bool needsAccountSetup = false;
  bool screeningPending = false;
  int secondRelayFailures = 0;
  DateTime assertionNow = DateTime.now();
  bool relayAuthEnabled = false;

  /// Enforces NIP-FI on every protected relay request and socket, as a real
  /// relay does. A mounted journey that a relay refused fails at teardown,
  /// after its own failures, unless it clears the refusals it expects.
  late final relay = StrictNipFiRelay(now: () => assertionNow);
  bool _checksRefusals = false;
  final _latest = <String, String>{};
  var _mints = 0;

  /// The header carrying the assertion an issuer last minted under [label]
  /// (`synthetic-assertion` or `organization-assertion`). Every mint has its
  /// own bytes, so a header captured before a renewal no longer matches.
  String bearer(String label) => 'Bearer ${_latest[label]}';

  /// What hosted relays' NIP-FI discovery answers; null fails discovery.
  bool? nipFiRequired = true;
  int discoveries = 0;
  bool expiredSession = false;
  bool denyAssertion = false;

  /// The `Date` the issuer's refusal carries, when [denyAssertion] is set.
  DateTime? denialDate;
  bool refuseUpgrade = false;
  String subject = 'journey-owner';
  String? accountEmail = 'owner@example.com';

  /// An organization realm, as an internal build's BUZZ_BUILDERLAB_URL and
  /// BUZZ_BUILDERLAB_RELAYS configure. Enable before [mount].
  static final organizationOrigin = Uri.parse('https://block.example.com');
  static const organizationRelayHost = 'buzz.block.example.com';
  bool organizationEnabled = false;
  String organizationSubject = 'journey-owner';
  String? organizationBound;
  int organizationBrowserStarts = 0;
  Future<void> Function()? beforeAssertionReturn;
  final socketHeaders = <Map<String, String>>[];
  bool offerProfile = true;
  bool profileUnavailable = false;
  int profileSaveFailures = 0;
  bool rejectList = false;
  int saveFailures = 0;
  final knownSaved = <String>{};
  bool missingList = false;
  bool loseCreateResponse = false;

  /// Creating one of these answers the service's 409 `taken` rejection.
  final takenNames = <String>{};
  bool loseClaimResponse = false;
  bool inviteExpired = false;
  String? claimError;
  final owned = <Map<String, dynamic>>[];
  final expiry = DateTime.now()
      .toUtc()
      .add(const Duration(minutes: 5))
      .toIso8601String();

  Map<String, dynamic> row(String name) => {
    'id': name,
    'name': name,
    'normalized_host': '$name.communities.buzz.xyz',
  };

  Future<void> initialize({
    bool localIdentity = true,
    bool cloudChoice = false,
    bool signedIn = true,
  }) async {
    FlutterSecureStorage.setMockInitialValues({});
    PendingDeepLinkNotifier.debugUriStreamOverride = const Stream<Uri>.empty();
    bound = cloudChoice ? null : keys.public;
    if (localIdentity) {
      await store.create(keys.nsec);
      await store.confirmBackup(
        BackupReceipt(
          backend: BuilderlabAccountClient.origin.origin,
          subject: 'journey-owner',
          pubkey: keys.public,
          backupId: 'backup-1',
        ),
      );
    }
    // A real exchange writes the credential used by both the flow and the
    // independent account verifier constructed during durable admission.
    if (!signedIn) return;
    final account = BuilderlabAccountClient();
    await account.exchange(code: 'synthetic-code', verifier: 'v' * 43);
    account.dispose();
  }

  http.Client client() => MockClient((request) async {
    requests.add(request);
    final path = request.url.path;
    Object result;
    if (path.endsWith('/exchange')) {
      expiredSession = false;
      result = {
        'session_credential': 'synthetic-session',
        'expires_at': expiry,
      };
    } else if (path.endsWith('/me')) {
      if (expiredSession) return http.Response('{}', 401);
      result = {
        'subject': subject,
        'email': accountEmail,
        'expires_at': expiry,
        'account_status': needsAccountSetup
            ? 'ACCOUNT_STATUS_NEEDS_DETAILS'
            : screeningPending
            ? 'ACCOUNT_STATUS_PENDING'
            : 'ACCOUNT_STATUS_OK',
        if (needsAccountSetup || screeningPending)
          'account_standing': {
            'details_status': 'ACCOUNT_DETAILS_STATUS_MISSING',
            'screening_status': 'ACCOUNT_SCREENING_STATUS_NOT_SCREENED',
          },
      };
    } else if (path.endsWith('/identity/assertions')) {
      await beforeAssertionReturn?.call();
      if (expiredSession) return http.Response('{}', 401);
      if (denyAssertion) {
        final date = denialDate;
        final headers = {if (date != null) 'date': HttpDate.format(date)};
        return http.Response('{}', 403, headers: headers);
      }
      final body = jsonDecode(request.body) as Map;
      if (bound != null && body['nostr_pubkey'] != bound) {
        return http.Response('{}', 403);
      }
      bound ??= body['nostr_pubkey'] as String;
      result = _assertion('synthetic-assertion', body, bound);
    } else if (_relayPaths.contains(path) || path.startsWith('/media/')) {
      final assertion = request.headers[StrictNipFiRelay.header];
      if (enforces(request.url)) {
        if (!relay.admits(request.url, assertion)) {
          return http.Response('', 401);
        }
      } else if (relayAuthEnabled) {
        expect(assertion, isNull);
      }
      expect(request.headers.containsKey('X-BB-Session-Credential'), isFalse);
      if (path == '/auth-transport') {
        return http.Response(
          '',
          302,
          headers: {'location': 'https://outside.example'},
        );
      }
      if (path.startsWith('/media/')) return http.Response.bytes([0], 200);
      result = path == '/upload'
          ? {
              'url': '${request.url.origin}/media/${'a' * 64}',
              'sha256': 'a' * 64,
              'size': request.bodyBytes.length,
              'type': request.headers['content-type'],
              'uploaded': 1,
            }
          : <Object>[];
    } else if (path.endsWith('/current')) {
      if (expiredSession) return http.Response('{}', 401);
      result = {
        'identity': bound == null ? null : {'pubkey_hex': bound},
      };
    } else if (path.endsWith('/status')) {
      await beforeStatusReturn?.call();
      result = {
        'current_nostr_pubkey': bound,
        'backup_nostr_pubkeys': cloudKeys.map((k) => k.public).toList(),
      };
    } else if (path.endsWith('/recovery')) {
      result = {
        'backups': [
          for (final k in cloudKeys)
            {
              'backup_id': 'backup-${k.public}',
              'nostr_pubkey': k.public,
              'secret_key': base64Url
                  .encode([
                    for (var i = 0; i < 64; i += 2)
                      int.parse(k.secret.substring(i, i + 2), radix: 16),
                  ])
                  .replaceAll('=', ''),
            },
        ],
        'failed_backup_ids': <String>[],
      };
    } else if (path.endsWith('/challenge')) {
      if (challengeStatus != null) return http.Response('{}', challengeStatus!);
      result = {
        'challenge_id': '12345678-1234-1234-1234-123456789abc',
        'nonce': 'a' * 43,
        'verification_code': '123456',
        'origin': BuilderlabAccountClient.origin.toString(),
        'expires_at': expiry,
      };
    } else if (path.endsWith('/verify')) {
      final event =
          jsonDecode(jsonDecode(request.body)['signed_payload'] as String)
              as Map;
      if (rejectedBindings.contains(event['pubkey'])) {
        return http.Response(
          jsonEncode({
            'error': {'code': bindReason, 'message': 'Rejected.'},
            'correlation_id': 'journey',
          }),
          bindStatus,
        );
      }
      bound = event['pubkey'] as String;
      result = {
        'identity': {'pubkey_hex': bound},
      };
    } else if (path.endsWith('/enrollment')) {
      await beforeEnrollmentReturn?.call();
      result = {
        'version': 1,
        'suite': {'kem_id': 16, 'kdf_id': 1, 'aead_id': 2},
        'recipient_key_id': 'test-key',
        'service_namespace': 'buzz',
        'owner_id': 'journey-owner',
        'backup_id': '12345678-1234-1234-1234-123456789abc',
        'nostr_pubkey': bound,
        'recipient_public_key': base64Url
            .encode([4, ...List.filled(64, 1)])
            .replaceAll('=', ''),
      };
    } else if (path.endsWith('/nsec-backups')) {
      await beforeUploadReturn?.call();
      result = {
        'stored': true,
        'backup_id': jsonDecode(request.body)['backup_id'],
      };
    } else if (path.endsWith('/v1/buzz/communities')) {
      final name = jsonDecode(request.body)['name'] as String;
      if (takenNames.contains(name)) {
        return http.Response(
          jsonEncode({
            'error': {
              'code': 'taken',
              'message': 'Community name is unavailable.',
            },
          }),
          409,
        );
      }
      final created =
          owned
              .where(
                (row) => row['name'] == name && row['owner_pubkey'] == bound,
              )
              .firstOrNull ??
          {...row(name), 'owner_pubkey': bound};
      if (!owned.contains(created)) owned.add(created);
      if (loseCreateResponse) {
        loseCreateResponse = false;
        throw AccountFailure.unavailable;
      }
      result = {'community': created};
    } else if (path.endsWith('/known-communities/list')) {
      if (rejectList) return http.Response('{}', 503);
      result = {
        if (rows.isNotEmpty)
          'communities': [
            for (final row in rows)
              {'community_url': 'wss://${row['normalized_host']}'},
          ],
      };
    } else if (path.endsWith('/known-communities/add')) {
      expect(request.method, 'POST');
      final url = jsonDecode(request.body)['community_url'] as String;
      knownSaved.add(url);
      if (saveFailures-- > 0) return http.Response('{}', 503);
      result = {
        'community': {'community_url': url},
      };
    } else if (path.endsWith('/communities/joined')) {
      if (rejectList) return http.Response('{}', 503);
      if (missingList) return http.Response('{}', 404);
      result = {'communities': rows};
    } else if (path == '/api/join-policy') {
      if (policyResponses.isNotEmpty) return policyResponses.removeAt(0);
      result = {
        'policy': {
          'version': request.url.host,
          'age_attestation_required': true,
          'terms_markdown': 'Be kind to this community.',
          'privacy_markdown': 'Your public profile is public.',
        },
      };
    } else if (path == '/api/invites/accept-policy') {
      if (inviteExpired) {
        return http.Response(jsonEncode({'error': 'invite_expired'}), 410);
      }
      result = {'receipt': 'synthetic-policy-receipt'};
    } else if (path == '/api/invites/claim') {
      if (claimError != null) {
        return http.Response(jsonEncode({'error': claimError}), 403);
      }
      if (loseClaimResponse) {
        loseClaimResponse = false;
        rows.add(row(request.url.host.split('.').first));
        throw AccountFailure.unavailable;
      }
      result = {'host': request.url.host};
    } else {
      throw StateError('Unexpected journey request: ${request.method} $path');
    }
    return http.Response(
      jsonEncode(result),
      200,
      headers: {'content-type': 'application/json'},
    );
  });

  static const _relayPaths = {
    '/query',
    '/profiles/search',
    '/upload',
    '/auth-transport',
  };

  /// Whether [url]'s relay refuses requests without a valid assertion: the
  /// organization relay, and hosted relays whose discovery requires NIP-FI.
  bool enforces(Uri url) =>
      relayAuthEnabled &&
      ((organizationEnabled && url.host == organizationRelayHost) ||
          (HostedEnvironment.requiresAuth(url.host) && nipFiRequired == true));

  Map<String, Object?> _assertion(String label, Map body, String? pubkey) {
    final expiresAt =
        assertionNow.add(const Duration(minutes: 5)).millisecondsSinceEpoch ~/
        1000;
    return {
      'assertion': _latest[label] = relay.issue(
        testAssertion('$label-${++_mints}'),
        relayUrl: body['relay_url'] as String,
        expiresAt: expiresAt,
      ),
      'nostr_pubkey': pubkey,
      'expires_at': expiresAt,
    };
  }

  http.Client organizationClient() => MockClient((request) async {
    requests.add(request);
    expect(request.url.origin, organizationOrigin.origin);
    final path = request.url.path;
    Object result;
    if (path.endsWith('/exchange')) {
      result = {
        'session_credential': 'organization-session',
        'expires_at': expiry,
      };
    } else if (path.endsWith('/me')) {
      result = {'subject': organizationSubject, 'expires_at': expiry};
    } else if (path.endsWith('/current')) {
      result = {
        'identity': organizationBound == null
            ? null
            : {'pubkey_hex': organizationBound},
      };
    } else if (path.endsWith('/identity/assertions')) {
      final body = jsonDecode(request.body) as Map;
      if (organizationBound != null &&
          body['nostr_pubkey'] != organizationBound) {
        return http.Response('{}', 403);
      }
      organizationBound ??= body['nostr_pubkey'] as String;
      result = _assertion('organization-assertion', body, organizationBound);
    } else {
      return http.Response('{}', 404);
    }
    return http.Response(
      jsonEncode(result),
      200,
      headers: {'content-type': 'application/json'},
    );
  });

  /// Stores an organization session as a completed sign-in would.
  Future<void> signInOrganization() async {
    final account = BuilderlabAccountClient(
      accountOrigin: organizationOrigin,
      httpClient: organizationClient(),
    );
    await account.exchange(code: 'synthetic-code', verifier: 'v' * 43);
    account.dispose();
  }

  HostedFlow createFlow(Ref ref) => activeFlow = createHostedFlow(
    ref,
    browserAuth: _Browser((uri) async {
      browserUrls.add(uri);
      browserStarts++;
      await beforeBrowserReturn?.call();
    }),
    probe: (community) async {
      probes.add(community);
      if (Uri.parse(community.relayUrl).host.startsWith('two.') &&
          secondRelayFailures-- > 0) {
        throw AccountFailure.unavailable;
      }
    },
  );

  /// Pumps the app over the synthetic boundaries. [realUploads] keeps the
  /// app's own upload service instead of the stand-in that counts uploads.
  Future<void> mount(
    WidgetTester tester, {
    bool openEntry = true,
    bool addingCommunity = true,
    bool realUploads = false,
    PairingCredentialValidator? pairingValidator,
    PairingSocketFactory? pairingSocketFactory,
  }) async {
    if (!_checksRefusals) {
      _checksRefusals = true;
      addTearDown(
        () => expect(relay.refusals, isEmpty, reason: 'A relay refused these'),
      );
    }
    await tester.binding.setSurfaceSize(const Size(440, 1100));
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      const MethodChannel('buzz/browser_auth'),
      (_) async => null,
    );
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      const MethodChannel('buzz/hosted_hpke'),
      (call) async => call.method == 'isSupported'
          ? true
          : {
              'enc': Uint8List.fromList([4, ...List.filled(64, 2)]),
              'ciphertext': Uint8List(48),
            },
    );
    await tester.pumpWidget(
      WidgetHelpers.testable(
        disableAnimations: true,
        overrides: [
          hostedFlowProvider.overrideWith(createFlow),
          if (!realUploads)
            mediaUploadServiceProvider.overrideWith((ref) {
              final uploads = _Uploads(this);
              ref.onDispose(uploads.dispose);
              return uploads;
            }),
          if (pairingValidator != null || pairingSocketFactory != null)
            pairingProvider.overrideWith(
              () => PairingNotifier(
                credentialValidator: pairingValidator,
                socketFactory: pairingSocketFactory,
              ),
            ),
          if (organizationEnabled) ...[
            organizationAccountProvider.overrideWith((ref) {
              final account = BuilderlabAccountClient(
                accountOrigin: organizationOrigin,
                httpClient: organizationClient(),
              );
              ref.onDispose(account.dispose);
              return account;
            }),
            organizationSignInProvider.overrideWith((ref) {
              final signIn = OrganizationSignIn(
                account: ref.watch(organizationAccountProvider)!,
                browser: _Browser(
                  (_) async => organizationBrowserStarts++,
                  origin: organizationOrigin,
                ),
                // As in production: only the organization's relay reconnects.
                reconnect: () async {
                  final config = ref.read(relayConfigProvider);
                  if (ref
                      .read(hostedRelayAuthProvider)
                      .organizationProtects(config)) {
                    await ref.read(relaySessionProvider.notifier).reconnect();
                  }
                },
              );
              ref.onDispose(signIn.dispose);
              unawaited(signIn.initialize());
              return signIn;
            }),
          ],
          if (relayAuthEnabled) ...[
            hostedRelayAuthProvider.overrideWith((ref) {
              final auth = HostedRelayAuth(
                ref.watch(builderlabAccountProvider),
                organization: ref.watch(organizationAccountProvider),
                organizationRelay: (relay) =>
                    organizationEnabled && relay.host == organizationRelayHost,
                enabled: true,
                now: () => assertionNow,
                discover: (_) async {
                  discoveries++;
                  return nipFiRequired ??
                      (throw http.ClientException('NIP-11 unreachable'));
                },
              );
              ref.onDispose(auth.dispose);
              return auth;
            }),
            relaySessionProvider.overrideWith(
              () => RelaySessionNotifier(
                socketFactory:
                    ({
                      required wsUrl,
                      required nsec,
                      required onMessage,
                      required onConnected,
                      required onDisconnected,
                    }) => _RelaySocket(
                      this,
                      wsUrl: wsUrl,
                      nsec: nsec,
                      onMessage: onMessage,
                      onConnected: onConnected,
                      onDisconnected: onDisconnected,
                    ),
              ),
            ),
          ],
          communitySnapshotWriterProvider.overrideWithValue((_) async {}),
          channelsProvider.overrideWith(_NoChannels.new),
          profileProvider.overrideWith(() => _Profile(this)),
          inviteJoinRecoveryProvider.overrideWithValue(
            (scope) => _Recovery(this, scope),
          ),
          selfHostedEntryProvider.overrideWithValue(
            SelfHostedEntry(
              accountStore: AccountIdentityStore(storage: identityStorage),
              probe: (community) async {
                probes.add(community);
                if (community.pubkey == refusedSelfHostedPubkey) {
                  throw StateError('Community refused entry');
                }
              },
            ),
          ),
        ],
        child: HostedAppGate(
          authenticated: true,
          child: Builder(
            builder: (context) => Center(
              child: FilledButton(
                onPressed: () => Navigator.of(context).push(
                  MaterialPageRoute<void>(
                    builder: (_) =>
                        OnboardingAppEntry(addingCommunity: addingCommunity),
                  ),
                ),
                child: const Text('Community home'),
              ),
            ),
          ),
        ),
      ),
    );
    await settle(tester);
    container = ProviderScope.containerOf(
      tester.element(find.byType(HostedAppGate)),
    );
    await container.read(authProvider.future);
    if (openEntry) {
      await tap(tester, 'Community home');
      expect(find.byType(OnboardingAppEntry), findsOneWidget);
    }
  }

  /// Recreate app owners while retaining secure storage and remote fixtures.
  Future<void> restart(WidgetTester tester) async {
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump();
    await Future<void>.delayed(Duration.zero);
    await tester.pump();
    await mount(tester, openEntry: false);
  }

  // HTTP response streams use real event-loop turns. Yield between frames so
  // spinner animation cannot exhaust the fake clock before those turns run.
  Future<void> settle(WidgetTester tester) async {
    for (var i = 0; i < 60; i++) {
      await Future<void>.delayed(Duration.zero);
      await tester.pump(const Duration(milliseconds: 50));
      if (i >= 15 && activeFlow?.stage != HostedFlowStage.working) return;
    }
    throw StateError(
      'Journey did not settle: ${flow.stage} / ${flow.problem}; requests: ${requests.map((r) => r.url.path).join(',')}',
    );
  }

  Future<void> tap(WidgetTester tester, String label) async {
    await tester.pump();
    await tester.tap(find.text(label).hitTestable());
    await settle(tester);
  }

  Future<void> link(
    WidgetTester tester,
    String name, {
    bool invite = true,
  }) async {
    container
        .read(pendingDeepLinkProvider.notifier)
        .open(
          Uri(
            scheme: 'buzz',
            host: invite ? 'join' : 'add-community',
            queryParameters: {
              'relay': 'wss://$name.communities.buzz.xyz',
              if (invite) 'code': 'invite-$name',
              if (!invite) 'name': name,
            },
          ),
        );
    await settle(tester);
  }

  List<http.Request> sent(String path) =>
      requests.where((r) => r.url.path.endsWith(path)).toList();

  Future<void> dispose(WidgetTester tester) async {
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump();
    await Future<void>.delayed(Duration.zero);
    await tester.pump();
    PendingDeepLinkNotifier.debugUriStreamOverride = null;
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      const MethodChannel('buzz/browser_auth'),
      null,
    );
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      const MethodChannel('buzz/hosted_hpke'),
      null,
    );
    await tester.binding.setSurfaceSize(null);
  }
}

/// Keeps direct reads working when an unrelated secure-storage entry breaks
/// enumeration, as can happen on Android after the identity picker is shown.
class JourneyIdentityStorage extends FlutterSecureStorage {
  bool failEnumeration = false;

  @override
  Future<Map<String, String>> readAll({
    AppleOptions? iOptions,
    AndroidOptions? aOptions,
    LinuxOptions? lOptions,
    WebOptions? webOptions,
    AppleOptions? mOptions,
    WindowsOptions? wOptions,
  }) async {
    if (failEnumeration) throw StateError('unrelated entry cannot decrypt');
    return super.readAll();
  }
}

class _NoChannels extends ChannelsNotifier {
  @override
  Future<List<Channel>> build() async => [];
}

// Replace relay metadata transport, not the production profile-offer logic.
class _Profile extends ProfileNotifier {
  _Profile(this.fixture);
  final HostedJourneyFixture fixture;
  @override
  Future<UserProfile?> build() async {
    if (fixture.profileUnavailable) throw StateError('relay unavailable');
    return fixture.offerProfile ? null : UserProfile(pubkey: fixture.bound!);
  }

  @override
  Future<void> updateDisplayName(String name) async {
    if (fixture.profileSaveFailures > 0) {
      fixture.profileSaveFailures--;
      throw StateError('profile save unavailable');
    }
    fixture.profileWrites.add(name);
  }

  @override
  Future<void> updateSetup(String name, String? avatarUrl) async {
    if (fixture.profileSaveFailures > 0) {
      fixture.profileSaveFailures--;
      throw StateError('profile save unavailable');
    }
    fixture.profileWrites.add(name);
    fixture.profileAvatars.add(avatarUrl);
  }
}

// Replace media transport so a setup avatar draft uploads without a relay.
final class _Uploads extends MediaUploadService {
  _Uploads(this.fixture)
    : super(
        baseUrl: 'https://media.example',
        nsec: null,
        pickGalleryImage: () async => null,
        pickGalleryVideo: () async => null,
      );
  final HostedJourneyFixture fixture;

  @override
  Future<BlobDescriptor> uploadBytes(
    Uint8List bytes, {
    required String mimeType,
    ValueChanged<double>? onProgress,
    UploadCancellationToken? cancellationToken,
  }) async {
    fixture.avatarUploads++;
    return BlobDescriptor(
      url: 'https://media.example/avatar.png',
      sha256: 'avatar',
      size: bytes.length,
      type: mimeType,
      uploaded: 1,
    );
  }
}

// This boundary proves pending-flag/retry ownership, not relay memberships.
class _Recovery implements InviteJoinRecovery {
  _Recovery(this.fixture, this.scope);
  final HostedJourneyFixture fixture;
  final InviteJoinRecoveryScope scope;
  @override
  Future<String?> ensureStarterChannels() async {
    fixture.recoveryScopes.add(scope);
    if (fixture.starterFailures-- > 0) throw AccountFailure.unavailable;
    return 'general';
  }
}

class _Browser extends BrowserAuth {
  _Browser(Future<void> Function(Uri) onStart, {super.origin})
    : super(
        openBrowser: (uri) async {
          await onStart(uri);
          return Uri.parse(BrowserAuth.callback)
              .replace(
                queryParameters: {
                  'state': uri.queryParameters['state']!,
                  'code': 'synthetic-code',
                },
              )
              .toString();
        },
      );
  @override
  Future<void> initialize() async {}
}

class _RelaySocket extends RelaySocket {
  _RelaySocket(
    this.fixture, {
    required super.wsUrl,
    required super.nsec,
    required super.onMessage,
    required super.onConnected,
    required super.onDisconnected,
  }) : url = wsUrl,
       _connected = onConnected,
       _disconnected = onDisconnected;
  final HostedJourneyFixture fixture;
  final String url;
  final void Function() _connected;
  final void Function(Object?) _disconnected;
  @override
  Future<void> connect() async {
    fixture.socketHeaders.add(Map.of(headers));
    final relay = Uri.parse(url);
    final assertion = headers[StrictNipFiRelay.header];
    if (!fixture.enforces(relay)) {
      expect(assertion, isNull);
    } else if (!fixture.relay.admits(relay, assertion, route: 'connect')) {
      _disconnected(const WebSocketException('unauthorized', 401));
      return;
    }
    if (fixture.refuseUpgrade) {
      _disconnected(const WebSocketException('refused', 403));
    } else {
      _connected();
    }
  }
}
