import 'dart:developer' as developer;

import '../outbox/text_outbox_store.dart';
import '../hosted/known_community_sync_provider.dart';
import '../hosted/hosted_relay_auth.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;

import '../community/community.dart';
import '../community/community_provider.dart';
import '../community/community_storage.dart';
import '../diagnostics/diagnostic_reporter.dart';
import '../hosted/community_entry_requirements.dart';
import '../relay/relay_provider.dart' show pubkeyFromNsec;

enum AuthStatus { unknown, unauthenticated, authenticated }

class AuthState {
  final AuthStatus status;
  final Community? community;

  const AuthState({required this.status, this.community});
}

/// Restores the active community without making connectivity load-bearing.
/// The relay session owns connection recovery after startup.
class AuthNotifier extends AsyncNotifier<AuthState> {
  @override
  Future<AuthState> build() async {
    // Read from storage directly — NOT from community providers.
    // Watching community providers here would create a circular dependency
    // because authenticateWithCommunity() writes to those providers.
    final storage = ref.read(communityStorageProvider);
    final communities = await storage.loadAll();
    if (communities.isEmpty) {
      _reconcileOutbox(storage);
      await syncCommunitySnapshot(ref, communities);
      return const AuthState(status: AuthStatus.unauthenticated);
    }

    var activeId = await storage.loadActiveId();
    while (communities.isNotEmpty) {
      final active =
          activeId != null && communities.any((w) => w.id == activeId)
          ? communities.firstWhere((w) => w.id == activeId)
          : communities.first;
      await storage.saveActiveId(active.id);

      if (_hasValidNsec(active.nsec)) {
        _reconcileOutbox(storage);
        await syncCommunitySnapshot(ref, communities);
        return AuthState(status: AuthStatus.authenticated, community: active);
      }

      await storage.remove(active.id);
      communities.removeWhere((community) => community.id == active.id);
      activeId = null;
      ref.invalidate(communityListProvider);
      ref.invalidate(activeCommunityProvider);
    }

    await storage.clearActiveId();
    _reconcileOutbox(storage);
    await syncCommunitySnapshot(ref, communities);
    return const AuthState(status: AuthStatus.unauthenticated);
  }

  /// Starts the orphan sweep without holding up sign-in. The outbox waits
  /// for it before delivering anything.
  void _reconcileOutbox(CommunityStorage storage) {
    final outbox = ref.read(textOutboxStoreProvider);
    outbox.reconciled = _removeOutboxOrphans(storage, outbox);
  }

  Future<void> _removeOutboxOrphans(
    CommunityStorage storage,
    TextOutboxStore outbox,
  ) async {
    try {
      final retained = <TextOutboxScope>{};
      final unknownSigners = <String>{};
      for (final membership in await storage.loadPersistedMemberships()) {
        final pubkey = pubkeyFromNsec(membership.nsec) ?? membership.pubkey;
        if (pubkey == null || pubkey.isEmpty) {
          unknownSigners.add(membership.id);
        } else {
          retained.add((
            communityId: membership.id,
            pubkey: pubkey.toLowerCase(),
          ));
        }
      }
      await outbox.removeOrphans(retained, unknownSigners: unknownSigners);
    } catch (error) {
      developer.log(
        'Message outbox could not be reconciled: ${error.runtimeType}',
        name: 'buzz.auth',
      );
    }
  }

  /// Authenticate with a community. Saves it and switches to it.
  /// Writes to storage directly to avoid circular dependency with community
  /// providers.
  Future<void> authenticateWithCommunity(
    Community community, {
    bool Function()? shouldContinue,
    bool activate = true,
  }) async {
    final sync = ref.read(knownCommunitySyncProvider);
    community = await sync?.prepareAddition(community) ?? community;
    return ref.read(communityTransitionProvider).runExclusive(() async {
      if (shouldContinue != null && !shouldContinue()) return;
      await CommunityEntryRequirements.verify(
        community,
        ref.read(builderlabAccountProvider),
      );
      if (shouldContinue != null && !shouldContinue()) return;
      if (activate) await ref.read(communityTransitionProvider).run();
      if (shouldContinue != null && !shouldContinue()) return;
      final storage = ref.read(communityStorageProvider);
      await storage.save(community);
      if (activate) {
        await storage.saveActiveId(community.id);
        // The derived member settles a frame later; name it on reports now.
        ref
            .read(diagnosticReporterProvider)
            .setMember(pubkeyFromNsec(community.nsec));
      }
      sync?.trigger();
      await syncStoredCommunitySnapshot(ref);

      // Invalidate community providers so other consumers pick up the new data.
      ref.invalidate(communityListProvider);
      ref.invalidate(activeCommunityProvider);

      if (activate) {
        state = AsyncData(
          AuthState(status: AuthStatus.authenticated, community: community),
        );
      }
    });
  }
}

bool _hasValidNsec(String? nsec) {
  if (nsec == null || nsec.isEmpty) return false;
  try {
    final decoded = nostr.Nip19.decode(payload: nsec);
    return decoded.prefix == nostr.Nip19Prefix.nsec &&
        decoded.data.length == 64;
  } catch (_) {
    return false;
  }
}

final authProvider = AsyncNotifierProvider<AuthNotifier, AuthState>(
  AuthNotifier.new,
);
