import 'dart:async';
import 'dart:io';

import 'package:flutter_secure_storage/flutter_secure_storage.dart';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:buzz/shared/auth/auth_provider.dart';
import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/community/community_provider.dart';
import 'package:buzz/shared/community/community_storage.dart';
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/push/push_bridge.dart';
import 'package:buzz/shared/outbox/text_outbox_store.dart';

import '../community/community_storage_test.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUp(() => FlutterSecureStorage.setMockInitialValues({}));
  test(
    'startup retains queued sends for memberships this build hides',
    () async {
      final secure = FakeSecureStorage();
      final storage = CommunityStorage(secure: secure);
      final keys = nostr.Keys.generate();
      final shown = Community.create(
        name: 'Shown',
        relayUrl: 'https://shown.example',
        nsec: keys.nsec,
      );
      final hidden = Community.create(
        name: 'Hidden',
        relayUrl: 'https://hidden.example',
        pubkey: keys.public,
        nsec: 'unreadable',
      );
      final unknown = Community.create(
        name: 'Unknown signer',
        relayUrl: 'https://unknown.example',
      );
      await storage.saveAll([shown, hidden, unknown]);
      final restricted = CommunityStorage(
        secure: secure,
        visible: (community) => community.id == shown.id,
      );
      final directory = await Directory.systemTemp.createTemp('outbox-auth');
      addTearDown(() => directory.delete(recursive: true));
      final outbox = TextOutboxStore(directory: () async => directory);
      addTearDown(outbox.close);
      final hiddenScope = (communityId: hidden.id, pubkey: keys.public);
      final unknownScope = (communityId: unknown.id, pubkey: keys.public);
      final orphan = (communityId: 'removed-community', pubkey: keys.public);
      final wrongSigner = (communityId: hidden.id, pubkey: 'a' * 64);
      for (final scope in [hiddenScope, unknownScope, orphan, wrongSigner]) {
        await outbox.enqueue(scope, '${scope.communityId}:${scope.pubkey}', (
          channelId: 'channel',
          parentId: null,
          rootId: null,
          text: 'a saved message',
          content: 'a saved message',
          recipients: const [],
          tags: const [],
          implicitSoloAgent: null,
          personal: false,
        ));
      }

      // Sign-in must not wait for the sweep's disk work.
      final disk = Completer<void>();
      final launch = TextOutboxStore(
        directory: () async {
          await disk.future;
          return directory;
        },
      );
      addTearDown(launch.close);
      final container = ProviderContainer(
        overrides: [
          communityStorageProvider.overrideWithValue(restricted),
          textOutboxStoreProvider.overrideWithValue(launch),
        ],
      );
      addTearDown(container.dispose);
      expect(
        (await container.read(authProvider.future)).community?.id,
        shown.id,
      );
      var swept = false;
      unawaited(launch.reconciled.then((_) => swept = true));
      await Future<void>.delayed(const Duration(milliseconds: 50));
      expect(swept, isFalse);
      disk.complete();
      await launch.reconciled;
      expect(
        (await outbox.list(hiddenScope)).single.draft.text,
        'a saved message',
      );
      expect(
        (await outbox.list(unknownScope)).single.draft.text,
        'a saved message',
      );
      expect(await outbox.list(orphan), isEmpty);
      expect(await outbox.list(wrongSigner), isEmpty);
    },
  );

  test('waits for transition teardown before replacing credentials', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final active = Community.create(
      name: 'Active',
      relayUrl: 'https://active.example',
      nsec: nostr.Keys.generate().nsec,
    );
    final replacement = Community.create(
      name: 'Replacement',
      relayUrl: 'https://replacement.example',
      nsec: nostr.Keys.generate().nsec,
    );
    await storage.save(active);
    await storage.saveActiveId(active.id);
    final container = ProviderContainer(
      overrides: [communityStorageProvider.overrideWithValue(storage)],
    );
    addTearDown(container.dispose);
    await container.read(authProvider.future);
    final teardown = Completer<void>();
    container.read(communityTransitionProvider).register(() => teardown.future);

    final authenticating = container
        .read(authProvider.notifier)
        .authenticateWithCommunity(replacement);
    await Future<void>.delayed(Duration.zero);

    expect(await storage.loadActiveId(), active.id);
    expect(
      (await storage.loadAll()).map((community) => community.id),
      isNot(contains(replacement.id)),
    );
    teardown.complete();
    await authenticating;
    expect(await storage.loadActiveId(), replacement.id);
    expect(
      (await storage.loadAll()).map((community) => community.id),
      contains(replacement.id),
    );
  });

  test('signing in names the new member at once', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final reporter = _MemberRecorder();
    final keys = nostr.Keys.generate();
    final container = ProviderContainer(
      overrides: [
        communityStorageProvider.overrideWithValue(storage),
        diagnosticReporterProvider.overrideWithValue(reporter),
      ],
    );
    addTearDown(container.dispose);
    await container.read(authProvider.future);

    await container
        .read(authProvider.notifier)
        .authenticateWithCommunity(
          Community.create(
            name: 'One',
            relayUrl: 'https://one.example',
            nsec: keys.nsec,
          ),
        );

    expect(reporter.member, keys.public);
  });

  test(
    'background batch addition preserves the first active community',
    () async {
      final storage = CommunityStorage(secure: FakeSecureStorage());
      final first = Community.create(
        name: 'First',
        relayUrl: 'wss://first.example',
        nsec: nostr.Keys('1'.padLeft(64, '0')).nsec,
      );
      final second = Community.create(
        name: 'Second',
        relayUrl: 'wss://second.example',
        nsec: nostr.Keys('1'.padLeft(64, '0')).nsec,
      );
      final container = ProviderContainer(
        overrides: [communityStorageProvider.overrideWithValue(storage)],
      );
      addTearDown(container.dispose);
      await container.read(authProvider.future);
      await container
          .read(authProvider.notifier)
          .authenticateWithCommunity(first);
      var transitions = 0;
      container.read(communityTransitionProvider).register(() async {
        transitions++;
      });
      await container
          .read(authProvider.notifier)
          .authenticateWithCommunity(second, activate: false);
      expect(await storage.loadActiveId(), first.id);
      expect(container.read(authProvider).value?.community?.id, first.id);
      expect((await storage.loadAll()).map((item) => item.id), [
        first.id,
        second.id,
      ]);
      expect(transitions, 0);
    },
  );

  test('waits for transition teardown before removing credentials', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final community = Community.create(
      name: 'Active',
      relayUrl: 'https://relay.example',
      nsec: nostr.Keys.generate().nsec,
    );
    await storage.save(community);
    await storage.saveActiveId(community.id);
    final container = ProviderContainer(
      overrides: [communityStorageProvider.overrideWithValue(storage)],
    );
    addTearDown(container.dispose);
    await container.read(authProvider.future);
    final teardown = Completer<void>();
    container.read(communityTransitionProvider).register(() => teardown.future);

    final signingOut = container
        .read(communityListProvider.notifier)
        .removeCommunity(community.id);
    await Future<void>.delayed(Duration.zero);

    expect(await storage.loadActiveId(), community.id);
    final saved = await storage.loadAll();
    expect(saved, hasLength(1));
    expect(saved.single.id, community.id);
    teardown.complete();
    await signingOut;
    expect(await storage.loadActiveId(), isNull);
    expect(await storage.loadAll(), isEmpty);
  });

  test('serializes overlapping switch and remove mutations', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final active = Community.create(
      name: 'Active',
      relayUrl: 'https://active.example',
      nsec: nostr.Keys.generate().nsec,
    );
    final replacement = Community.create(
      name: 'Replacement',
      relayUrl: 'https://replacement.example',
      nsec: nostr.Keys.generate().nsec,
    );
    await storage.save(active);
    await storage.save(replacement);
    await storage.saveActiveId(active.id);
    final container = ProviderContainer(
      overrides: [communityStorageProvider.overrideWithValue(storage)],
    );
    addTearDown(container.dispose);
    await container.read(authProvider.future);
    await container.read(communityListProvider.future);
    final teardown = Completer<void>();
    container.read(communityTransitionProvider).register(() => teardown.future);

    final switching = container
        .read(communityListProvider.notifier)
        .switchCommunity(replacement.id);
    final signingOut = container
        .read(communityListProvider.notifier)
        .removeCommunity(replacement.id);
    await Future<void>.delayed(Duration.zero);

    expect(await storage.loadActiveId(), active.id);
    teardown.complete();
    await Future.wait([switching, signingOut]);

    expect(await storage.loadActiveId(), active.id);
    expect(
      (await storage.loadAll()).map((community) => community.id),
      unorderedEquals([active.id]),
    );
    final auth = await container.read(authProvider.future);
    expect(auth.status, AuthStatus.authenticated);
    expect(auth.community?.id, active.id);
  });

  test(
    'removes an invalid saved community instead of authenticating',
    () async {
      final storage = CommunityStorage(secure: FakeSecureStorage());
      final invalid = Community.create(
        name: 'Invalid',
        relayUrl: 'https://relay.example',
        nsec: 'not-an-nsec',
      );
      await storage.save(invalid);
      await storage.saveActiveId(invalid.id);
      final snapshots = <List<Community>>[];
      final container = ProviderContainer(
        overrides: [
          communityStorageProvider.overrideWithValue(storage),
          communitySnapshotWriterProvider.overrideWithValue((
            communities,
          ) async {
            snapshots.add(List.of(communities));
          }),
        ],
      );
      addTearDown(container.dispose);

      final auth = await container.read(authProvider.future);

      expect(auth.status, AuthStatus.unauthenticated);
      expect(await storage.loadAll(), isEmpty);
      expect(await storage.loadActiveId(), isNull);
      expect(snapshots.last, isEmpty);
    },
  );

  test('authenticate exports the complete stored community snapshot', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final existing = Community.create(
      name: 'Existing',
      relayUrl: 'https://existing.example',
      nsec: nostr.Keys.generate().nsec,
    );
    final added = Community.create(
      name: 'Added',
      relayUrl: 'https://added.example',
      nsec: nostr.Keys.generate().nsec,
    );
    await storage.save(existing);
    final snapshots = <List<Community>>[];
    final container = ProviderContainer(
      overrides: [
        communityStorageProvider.overrideWithValue(storage),
        communitySnapshotWriterProvider.overrideWithValue((communities) async {
          snapshots.add(List.of(communities));
        }),
      ],
    );
    addTearDown(container.dispose);

    await container
        .read(authProvider.notifier)
        .authenticateWithCommunity(added);

    expect(snapshots.last.map((community) => community.id), {
      existing.id,
      added.id,
    });
  });

  test('removing the active community updates the shared snapshot', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final first = Community.create(
      name: 'First',
      relayUrl: 'https://first.example',
      nsec: nostr.Keys.generate().nsec,
    );
    final second = Community.create(
      name: 'Second',
      relayUrl: 'https://second.example',
      nsec: nostr.Keys.generate().nsec,
    );
    await storage.save(first);
    await storage.save(second);
    await storage.saveActiveId(first.id);
    final snapshots = <List<Community>>[];
    final journaledCommunityIds = <String>[];
    final container = ProviderContainer(
      overrides: [
        communityStorageProvider.overrideWithValue(storage),
        communitySnapshotWriterProvider.overrideWithValue((communities) async {
          snapshots.add(List.of(communities));
        }),
        communityPushLeaseRevocationEnqueuerProvider.overrideWithValue((
          community,
        ) async {
          journaledCommunityIds.add(community.id);
          return true;
        }),
        communityPushLeaseRevocationTriggerProvider.overrideWithValue(
          () async {},
        ),
      ],
    );
    addTearDown(container.dispose);
    await container.read(authProvider.future);

    await container
        .read(communityListProvider.notifier)
        .removeCommunity(first.id);

    expect(
      snapshots.any((snapshot) {
        return snapshot.length == 1 && snapshot.single.id == second.id;
      }),
      isTrue,
    );
    expect(
      snapshots.last.map((community) => community.id),
      isNot(contains(first.id)),
    );
    expect(journaledCommunityIds, [first.id]);
  });

  test(
    'snapshot export failure does not gate startup authentication',
    () async {
      final storage = CommunityStorage(secure: FakeSecureStorage());
      final community = Community.create(
        name: 'Existing',
        relayUrl: 'https://existing.example',
        nsec: nostr.Keys.generate().nsec,
      );
      await storage.save(community);
      await storage.saveActiveId(community.id);
      final container = ProviderContainer(
        overrides: [
          communityStorageProvider.overrideWithValue(storage),
          communitySnapshotWriterProvider.overrideWithValue((_) async {
            throw PlatformException(
              code: 'save_failed',
              message: 'Keychain unavailable',
            );
          }),
        ],
      );
      addTearDown(container.dispose);

      final auth = await container.read(authProvider.future);

      expect(auth.status, AuthStatus.authenticated);
      expect(auth.community?.id, community.id);
      expect(pushCommunitySnapshotError.value, contains('save_failed'));
    },
  );

  test('snapshot export failure does not gate direct authentication', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final community = Community.create(
      name: 'Added',
      relayUrl: 'https://added.example',
      nsec: nostr.Keys.generate().nsec,
    );
    final container = ProviderContainer(
      overrides: [
        communityStorageProvider.overrideWithValue(storage),
        communitySnapshotWriterProvider.overrideWithValue((_) async {
          throw PlatformException(
            code: 'save_failed',
            message: 'Keychain unavailable',
          );
        }),
      ],
    );
    addTearDown(container.dispose);

    await container
        .read(authProvider.notifier)
        .authenticateWithCommunity(community);

    final auth = await container.read(authProvider.future);
    expect(auth.status, AuthStatus.authenticated);
    expect(auth.community?.id, community.id);
    expect((await storage.loadAll()).single.id, community.id);
  });

  test('falls through to the next valid saved community', () async {
    final storage = CommunityStorage(secure: FakeSecureStorage());
    final invalid = Community.create(
      name: 'Invalid',
      relayUrl: 'https://invalid.example',
    );
    final valid = Community.create(
      name: 'Valid',
      relayUrl: 'https://valid.example',
      nsec: nostr.Keys.generate().nsec,
    );
    await storage.save(invalid);
    await storage.save(valid);
    await storage.saveActiveId(invalid.id);
    final container = ProviderContainer(
      overrides: [communityStorageProvider.overrideWithValue(storage)],
    );
    addTearDown(container.dispose);

    final auth = await container.read(authProvider.future);

    expect(auth.status, AuthStatus.authenticated);
    expect(auth.community?.id, valid.id);
    expect(await storage.loadActiveId(), valid.id);
  });
}

class _MemberRecorder extends NoopDiagnosticReporter {
  @override
  String? member;

  @override
  void setMember(String? pubkey) => member = pubkey;
}
