import 'dart:async';
import 'dart:convert';

import 'package:fake_async/fake_async.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:shared_preferences/shared_preferences.dart';
import 'package:shared_preferences_platform_interface/shared_preferences_platform_interface.dart';
import 'package:buzz/shared/read_state/read_state_format.dart';
import 'package:buzz/shared/read_state/read_state_manager.dart';
import 'package:buzz/shared/read_state/read_state_storage.dart';
import 'package:buzz/shared/read_state/thread_follows_format.dart';
import 'package:buzz/shared/relay/read_state_snapshot.dart';
import 'package:buzz/shared/relay/relay.dart';

import '../../../helpers/signed_event.dart';

const _relayUrl = 'https://relay.example';

void main() {
  test('dispose flushes a pending publish after marking disposed', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final nsec = keychain.nsec;
    final crypto = ReadStateCrypto.tryCreate(
      nsec: nsec,
      pubkey: keychain.public,
    );
    final relay = _FakeSignedEventRelay();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto!,
      relaySession: null,
      signedEventRelay: relay,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );

    manager.markContextRead('channel-1', 42);
    manager.dispose();

    final submitted = await relay.submitted.future.timeout(
      const Duration(seconds: 1),
    );
    expect(submitted.kind, EventKind.readState);
    expect(
      submitted.tags.any(
        (tag) => tag.length == 2 && tag[0] == 't' && tag[1] == 'read-state',
      ),
      isTrue,
    );
  });

  // A permanent snapshot failure ends the wait for the first landing's
  // baseline; a temporary one keeps it, so missing marks stay unknown.
  for (final (name, error, permanent) in <(String, Object, bool)>[
    (
      'over the snapshot cap',
      RelayException(413, '{"error":"read_state_snapshot exceeds limit"}'),
      true,
    ),
    (
      'an unreadable stored event',
      RelayException(503, '{"error":"$readStateSnapshotUnreadableError"}'),
      true,
    ),
    (
      'no snapshot descriptor',
      const FormatException('Atomic read-state snapshot not discovered'),
      true,
    ),
    (
      'a storage failure',
      RelayException(
        503,
        '{"error":"read_state_snapshot unavailable; cannot prove complete"}',
      ),
      false,
    ),
    ('an unknown 503 body', RelayException(503, 'upstream unavailable'), false),
    ('a timeout', TimeoutException('offline'), false),
    (
      'an invalid envelope',
      const FormatException('Incomplete or mismatched read-state snapshot'),
      false,
    ),
  ]) {
    test('first-landing baseline after $name', () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keys = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keys.nsec,
        pubkey: keys.public,
      )!;
      final session = _FakeRelaySession()..fetchError = error;
      final manager = ReadStateManager(
        pubkey: keys.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: session,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
        now: () => 2000,
      );
      await manager.initialize();
      manager.markContextRead('marked', 1500);
      manager.seedInitialContextsRead({'marked': 1990, 'unmarked': 1990});
      // A later landing never replaces the capture.
      manager.seedInitialContextsRead({'unmarked': 1999});
      expect(manager.loadPending, !permanent);
      expect(manager.remoteUnsupported, permanent);
      expect(manager.effectiveContexts, {
        'marked': 1500,
        if (permanent) 'unmarked': 1990,
      });
      expect(session.fetchCount, 1);
      manager.dispose(flushPending: false);
    });
  }

  test('disables remote sync after relay rejects read-state kind', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final nsec = keychain.nsec;
    final crypto = ReadStateCrypto.tryCreate(
      nsec: nsec,
      pubkey: keychain.public,
    );
    final relay = _UnsupportedKindSignedEventRelay();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto!,
      relaySession: null,
      signedEventRelay: relay,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );

    manager.markContextRead('channel-1', 42);
    await manager.flush();

    manager.markContextRead('channel-2', 43);
    await manager.flush();

    expect(relay.submitCount, 1);
    expect(manager.getEffectiveTimestamp('channel-2'), 43);
  });

  test(
    'disables remote sync after token permanently lacks write scope',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final nsec = keychain.nsec;
      final crypto = ReadStateCrypto.tryCreate(
        nsec: nsec,
        pubkey: keychain.public,
      );
      final relay = _MissingScopeSignedEventRelay();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto!,
        relaySession: null,
        signedEventRelay: relay,
        remoteEnabled: true,
        onChanged: () {},
        now: () => 2000,
      );

      manager.markContextRead('channel-1', 42);
      await manager.flush();

      manager.markContextRead('channel-2', 43);
      await manager.flush();

      expect(relay.submitCount, 1);
      expect(manager.getEffectiveTimestamp('channel-2'), 43);
    },
  );

  test('overflows a large frontier set instead of evicting', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final relay = _FakeSignedEventRelay();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: null,
      signedEventRelay: relay,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );

    // About 100 KiB of message marks, more than NIP-44 can encrypt.
    for (var index = 0; index < 1400; index++) {
      manager.markContextRead(
        'thread:${index.toString().padLeft(64, '0')}',
        index + 1,
      );
    }
    manager.markContextRead('channel-1', 5);
    await manager.flush();

    manager.markContextRead('thread:new', 2000);
    await manager.flush();

    expect(relay.submitCount, greaterThan(2));
    final published = mergeReadStateContexts([
      for (final content in relay.contents)
        decodeReadStateBlob(crypto.decrypt(content))!.contexts,
    ]);
    for (final content in relay.contents) {
      expect(
        utf8.encode(crypto.decrypt(content)).length,
        lessThanOrEqualTo(readStatePlaintextBytes),
      );
    }
    expect(published['channel-1'], 5);
    expect(published['thread:new'], 2000);
    expect(published['thread:${'0' * 64}'], 1);
    expect(published.length, 1402);
    manager.dispose(flushPending: false);
  });

  test('publishes locally advanced values, not merged peer maxima', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final session = _FakeRelaySession();
    final relay = _FakeSignedEventRelay();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: session,
      signedEventRelay: relay,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );
    session.historyEvents = [
      _readStateEvent(
        pubkey: keychain.public,
        crypto: crypto,
        clientId: 'web-client',
        slotId: 'web-slot',
        contexts: {
          'channel-1': 100,
          'activity:channel-1': 120,
          'msg:a': 110,
          'seen:channel-1': 130,
        },
        createdAt: 100,
      ),
    ];

    await manager.initialize();
    manager.markContextRead('channel-1', 10);
    await manager.flush();

    // The web app may prune `msg:a` once `activity:` reads it, so this
    // device must not bring it back. It still reads it locally.
    expect(manager.getEffectiveTimestamp('msg:a'), 110);
    expect(manager.getEffectiveTimestamp('seen:channel-1'), 130);
    expect(manager.getEffectiveTimestamp('channel-1'), 100);
    final published = decodeReadStateBlob(
      crypto.decrypt(relay.contents.last),
    )!.contexts;
    expect(published, {'channel-1': 10});
  });

  for (final ownSlot in [false, true]) {
    test(
      'unknown version blocks publication only for own slot: $ownSlot',
      () async {
        SharedPreferences.setMockInitialValues({});
        final prefs = await SharedPreferences.getInstance();
        final keychain = nostr.Keys.generate();
        final crypto = ReadStateCrypto.tryCreate(
          nsec: keychain.nsec,
          pubkey: keychain.public,
        )!;
        final slot = ReadStateStorage(
          prefs,
        ).getOrCreateSlotId(keychain.public, _relayUrl);
        final session = _FakeRelaySession()
          ..historyEvents = [
            _readStateEvent(
              pubkey: keychain.public,
              crypto: crypto,
              clientId: 'future-client',
              slotId: ownSlot ? slot : 'f' * 32,
              contexts: {'channel-1': 100},
              createdAt: 100,
              version: 2,
            ),
          ];
        final relay = _FakeSignedEventRelay();
        final manager = ReadStateManager(
          pubkey: keychain.public,
          relayUrl: _relayUrl,
          prefs: prefs,
          crypto: crypto,
          relaySession: session,
          signedEventRelay: relay,
          remoteEnabled: true,
          onChanged: () {},
          now: () => 2000,
        );
        manager.markContextRead('channel-1', 10);
        await manager.flush();
        expect(manager.getEffectiveTimestamp('channel-1'), 10);
        expect(relay.contents, ownSlot ? isEmpty : hasLength(1));
        expect(manager.syncError, ownSlot ? isStateError : isNull);
        if (!ownSlot) {
          expect(
            decodeReadStateBlob(
              crypto.decrypt(relay.contents.single),
            )!.contexts,
            {'channel-1': 10},
          );
        }
        manager.dispose(flushPending: false);
      },
    );
  }

  test(
    'upgrade carries legacy publishable frontiers into the journal',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      ReadStateStorage(prefs).write(
        keychain.public,
        _relayUrl,
        {'channel-1': 10, 'thread:root': 20, 'msg:a': 30, 'seeded': 40},
        {'channel-1', 'thread:root', 'msg:a'},
        {},
      );
      final relay = _FakeSignedEventRelay();
      ReadStateManager create() => ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: null,
        signedEventRelay: relay,
        remoteEnabled: true,
        onChanged: () {},
        now: () => 2000,
      );
      final manager = create();
      await manager.flush();
      expect(
        decodeReadStateBlob(crypto.decrypt(relay.contents.single))!.contexts,
        {'channel-1': 10, 'thread:root': 20},
      );
      manager.dispose(flushPending: false);
      final restarted = create();
      expect(restarted.getEffectiveTimestamp('msg:a'), 30);
      expect(restarted.getEffectiveTimestamp('seeded'), 40);
      restarted.markContextRead('new-channel', 50);
      await restarted.flush();
      expect(
        decodeReadStateBlob(crypto.decrypt(relay.contents.last))!.contexts,
        {'channel-1': 10, 'thread:root': 20, 'new-channel': 50},
      );
      restarted.dispose(flushPending: false);
    },
  );

  test('publishes again when a debounce fires during a publish', () async {
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;

    for (final failFirst in [false, true]) {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      fakeAsync((async) {
        final relay = _ParkedSignedEventRelay(failFirst: failFirst);
        final manager = ReadStateManager(
          pubkey: keychain.public,
          relayUrl: _relayUrl,
          prefs: prefs,
          crypto: crypto,
          relaySession: null,
          signedEventRelay: relay,
          remoteEnabled: true,
          onChanged: () {},
          now: () => 2000,
        );

        manager.markContextRead('a-$failFirst', 10);
        async.elapse(const Duration(seconds: 5));
        // Publish A has its snapshot and waits on the relay.
        expect(relay.contents, hasLength(1));

        manager.markContextRead('b-$failFirst', 20);
        async.elapse(const Duration(seconds: 5));
        expect(relay.contents, hasLength(1));

        relay.release();
        async.flushMicrotasks();

        expect(relay.contents, hasLength(2), reason: 'failFirst=$failFirst');
        final second = decodeReadStateBlob(
          crypto.decrypt(relay.contents.last),
        )!.contexts;
        expect(second['b-$failFirst'], 20);
        expect(second['a-$failFirst'], 10);
        manager.dispose(flushPending: false);
      });
    }
  });

  test('a publish with nothing new skips the snapshot', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final relay = _FakeRelaySession();
    final signer = _FakeSignedEventRelay();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: relay,
      signedEventRelay: signer,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );

    manager.markContextRead('a', 10);
    await manager.flush();
    expect(relay.fetchCount, 1);
    expect(signer.submitCount, 1);

    // Each resume schedules a publish after its re-sync. With nothing
    // unpublished it must not download the whole read state again.
    await manager.flush();
    expect(relay.fetchCount, 1);
    expect(signer.submitCount, 1);

    manager.markContextRead('b', 20);
    await manager.flush();
    expect(relay.fetchCount, 2);
    expect(signer.submitCount, 2);
    final blob = decodeReadStateBlob(crypto.decrypt(signer.contents.last))!;
    expect(blob.contexts, {'a': 10, 'b': 20});

    manager.dispose(flushPending: false);
  });

  test(
    'a publish after a failed snapshot retries it, then skips again',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      final relay = _FakeRelaySession()..failNextFetch = true;
      var notifications = 0;
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: relay,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () => notifications++,
      );

      await manager.initialize();
      expect(manager.syncError, isNotNull);
      expect(relay.fetchCount, 1);
      relay.historyEvents = [
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'desktop',
          slotId: 'desktop-slot',
          contexts: {'channel-1': 100},
          createdAt: 100,
        ),
      ];
      final notified = notifications;
      // Nothing to send, but the last snapshot failed, so the publish runs
      // in full and its own snapshot is the retry. Readers hear about the
      // marks it brought in, since nothing is published to echo them.
      await manager.flush();
      expect(manager.syncError, isNull);
      expect(relay.fetchCount, 2);
      expect(manager.getEffectiveTimestamp('channel-1'), 100);
      expect(notifications, greaterThan(notified));

      // In sync after a good snapshot: the next publish skips its snapshot.
      await manager.flush();
      expect(manager.syncError, isNull);
      expect(relay.fetchCount, 2);

      manager.dispose(flushPending: false);
    },
  );

  test(
    'retains recent frontiers without a count eviction across restart',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keys = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keys.nsec,
        pubkey: keys.public,
      )!;
      const now = 1800000000;
      ReadStateManager create() => ReadStateManager(
        pubkey: keys.public,
        relayUrl: 'https://relay.example',
        prefs: prefs,
        crypto: crypto,
        relaySession: null,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
        now: () => now,
      );
      final first = create();
      first.markContextRead('old', now - readStateHorizonSeconds - 1);
      for (var i = 0; i < 1200; i++) {
        first.markContextRead('thread:$i', now - 10);
      }
      await first.flush();
      first.dispose(flushPending: false);
      final restarted = create();
      expect(restarted.getEffectiveTimestamp('old'), isNull);
      expect(restarted.effectiveContexts.length, 1200);
      restarted.dispose(flushPending: false);
    },
  );

  test('each community keeps its own slot, seeded from the shared one, '
      'and none takes the shared marks', () async {
    SharedPreferences.setMockInitialValues({
      'buzz.nip-rs.slot-id:pk': 'a' * 32,
      'buzz.channel-read-state.v2:pk':
          '{"channel-1":"2026-01-01T00:00:00.000",'
          '"thread-activity:root-1":"2026-01-01T00:00:00.000"}',
      'buzz.channel-read-state.publishable.v1:pk':
          '["channel-1","thread-activity:root-1"]',
    });
    final prefs = await SharedPreferences.getInstance();
    final storage = ReadStateStorage(prefs);

    // Both communities keep publishing to the slot they already have.
    expect(storage.getOrCreateSlotId('pk', _relayUrl), 'a' * 32);
    expect(storage.getOrCreateSlotId('pk', 'https://other.example'), 'a' * 32);
    storage.writeSlotId('pk', 'https://other.example', 'b' * 32);
    expect(storage.getOrCreateSlotId('pk', _relayUrl), 'a' * 32);

    // The shared marks may be another community's, and the relay keeps
    // the published ones, so neither community takes them.
    expect(storage.read('pk', _relayUrl).contexts, isEmpty);
    expect(storage.read('pk', 'https://other.example').contexts, isEmpty);
    expect(prefs.containsKey('buzz.channel-read-state.v2:pk'), isFalse);
    expect(
      prefs.containsKey('buzz.channel-read-state.publishable.v1:pk'),
      isFalse,
    );
  });

  test('carries merged unread groups in the unread record, and drops message '
      'groups and v1 override keys', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    const ownGroup = {
      'ov_s:channel-1': 1990,
      'ov_c:channel-1': 1980,
      'ov_b:channel-1': 90,
    };
    final oldMessage = 'msg:${'d' * 64}';
    final session = _FakeRelaySession()
      ..historyEvents = [
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'web-client',
          slotId: 'web-unread',
          unread: true,
          // `ov_s:channel-9` alone is a partial group, rejected whole.
          contexts: {
            'channel-1': 90,
            ...ownGroup,
            'ov_s:channel-9': 1995,
            oldMessage: 95,
            'ov_c:$oldMessage': 1996,
            'ov_c:channel-2': 1970,
            'channel-2': 80,
          },
          createdAt: 100,
        ),
        // A v1 record's override keys are not v2 intent: never imported.
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'old-client',
          slotId: 'old-slot',
          contexts: {
            'channel-4': 70,
            'ov_s:channel-4': 1990,
            'ov_c:channel-4': 0,
            'ov_b:channel-4': 70,
          },
          createdAt: 100,
        ),
      ];
    final relay = _FakeSignedEventRelay();
    ReadStateManager open(_FakeSignedEventRelay relay, {bool live = true}) =>
        ReadStateManager(
          pubkey: keychain.public,
          relayUrl: _relayUrl,
          prefs: prefs,
          crypto: crypto,
          relaySession: live ? session : null,
          signedEventRelay: relay,
          remoteEnabled: true,
          onChanged: () {},
          now: () => 2000,
        );
    final manager = open(relay);

    await manager.initialize();
    expect(manager.activeChannelOverrides, {'channel-1'});
    manager.markContextRead('channel-3', 200);
    await manager.flush();

    Map<String, int> unread(_FakeSignedEventRelay relay) => decodeReadStateBlob(
      crypto.decrypt(relay.unreadContents.last),
      version: 2,
    )!.contexts;
    // Groups and their frontiers only: no read positions, no v1 keys.
    expect(unread(relay), {
      'channel-1': 90,
      ...ownGroup,
      'channel-2': 80,
      'ov_c:channel-2': 1970,
    });
    // Read positions stay in v1, without any override key.
    final positions = decodeReadStateBlob(
      crypto.decrypt(relay.contents.first),
    )!.contexts;
    expect(positions.keys.where((key) => key.startsWith('ov_')), isEmpty);
    manager.dispose(flushPending: false);

    // A restart without the relay still carries the groups.
    final restartedRelay = _FakeSignedEventRelay();
    final restarted = open(restartedRelay, live: false);
    expect(restarted.activeChannelOverrides, {'channel-1'});
    restarted.markContextRead('channel-3', 300);
    await restarted.flush();
    expect(restartedRelay.unreadContents, isEmpty);
  });

  test(
    'rejects unread groups that are malformed or have no frontier',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      final session = _FakeRelaySession()
        ..historyEvents = [
          _readStateEvent(
            pubkey: keychain.public,
            crypto: crypto,
            clientId: 'peer',
            slotId: 'peer-unread',
            unread: true,
            contexts: const {
              // Its ov_b: sibling is invalid, so this is not a tombstone.
              'bad-sibling': 100,
              'ov_c:bad-sibling': 1907,
              // Complete counters, but no frontier for `no-frontier`.
              'ov_s:no-frontier': 1902,
              'ov_c:no-frontier': 1901,
              'ov_b:no-frontier': 50,
              'channel-1': 90,
              'ov_s:channel-1': 1902,
              'ov_c:channel-1': 1901,
              'ov_b:channel-1': 90,
            },
            rawContexts: const {'ov_b:bad-sibling': 'invalid'},
            createdAt: 100,
          ),
        ];
      final relay = _FakeSignedEventRelay();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: session,
        signedEventRelay: relay,
        remoteEnabled: true,
        onChanged: () {},
        now: () => 2000,
      );

      await manager.initialize();
      await manager.flush();

      expect(
        decodeReadStateBlob(
          crypto.decrypt(relay.unreadContents.single),
          version: 2,
        )!.contexts,
        {
          'channel-1': 90,
          'ov_s:channel-1': 1902,
          'ov_c:channel-1': 1901,
          'ov_b:channel-1': 90,
        },
      );
      manager.dispose(flushPending: false);
    },
  );

  test(
    'publishes the last unread record when merged groups do not fit',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      final session = _FakeRelaySession()
        ..historyEvents = [
          _readStateEvent(
            pubkey: keychain.public,
            crypto: crypto,
            clientId: 'peer',
            slotId: 'peer-unread',
            unread: true,
            contexts: {
              for (var index = 0; index < 320; index++) ...{
                index.toString().padLeft(36, 'c'): 100,
                'ov_s:${index.toString().padLeft(36, 'c')}': 1902,
                'ov_c:${index.toString().padLeft(36, 'c')}': 1901,
                'ov_b:${index.toString().padLeft(36, 'c')}': 100,
              },
            },
            createdAt: 100,
          ),
        ];
      final relay = _FakeSignedEventRelay();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: session,
        signedEventRelay: relay,
        remoteEnabled: true,
        onChanged: () {},
        now: () => 2000,
      );

      await manager.initialize();
      expect(manager.markChannelUnread('channel-9'), isFalse);
      manager.markContextRead('channel-1', 300);
      await manager.flush();

      // Read positions still publish; the unread record has nothing it may send.
      expect(relay.submitCount, 1);
      expect(relay.unreadContents, isEmpty);
      expect(manager.getEffectiveTimestamp('channel-1'), 300);
    },
  );

  test(
    'partial publication survives restart and retries exact signed bytes',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keys = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keys.nsec,
        pubkey: keys.public,
      )!;
      final session = _JournalRelaySession();
      ReadStateManager create() => ReadStateManager(
        pubkey: keys.public,
        relayUrl: 'https://relay.example',
        prefs: prefs,
        crypto: crypto,
        relaySession: session,
        signedEventRelay: SignedEventRelay(session: session, nsec: keys.nsec),
        remoteEnabled: true,
        onChanged: () {},
        now: () => 1800000000,
      );
      final manager = create();
      for (var i = 0; i < 1100; i++) {
        manager.markContextRead(
          'thread:${i.toRadixString(16).padLeft(64, '0')}',
          1799999900,
        );
      }
      await manager.flush();
      expect(manager.syncError, isNotNull);
      expect(session.attempts, hasLength(2));
      final unknown = session.attempts.last;
      final saved = ReadStateStorage(prefs).readJournal(
        '${keys.public}:${Uri.encodeComponent('https://relay.example')}',
      )!;
      expect((saved['pending'] as Map).length, 1);
      expect((saved['local'] as Map).length, 1100);
      manager.dispose(flushPending: false);

      session.failSecond = false;
      final restarted = create();
      await restarted.flush();
      expect(restarted.syncError, isNull);
      expect(session.attempts[2].toJson(), unknown.toJson());
      expect(
        (ReadStateStorage(prefs).readJournal(
              '${keys.public}:${Uri.encodeComponent('https://relay.example')}',
            )!['pending']
            as Map),
        isEmpty,
      );
      final published = mergeReadStateContexts([
        for (final event in session.retained.values)
          decodeReadStateBlob(crypto.decrypt(event.content))!.contexts,
      ]);
      expect(published.length, 1100);
      final before = session.attempts.length;
      await restarted.flush();
      expect(session.attempts.length, before);
      restarted.dispose(flushPending: false);
    },
  );

  group('timestamp-refused pending update', () {
    const signedAt = 1800000000;
    late SharedPreferences prefs;
    late nostr.Keys keys;
    late ReadStateCrypto crypto;
    late _RefusingRelaySession session;
    late int now;

    ReadStateManager create() => ReadStateManager(
      pubkey: keys.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: session,
      signedEventRelay: SignedEventRelay(session: session, nsec: keys.nsec),
      remoteEnabled: true,
      onChanged: () {},
      now: () => now,
    );

    Map<String, Object?> journal() => ReadStateStorage(
      prefs,
    ).readJournal('${keys.public}:${Uri.encodeComponent(_relayUrl)}')!;

    // Leaves one signed update pending: the send times out unseen.
    Future<NostrEvent> leavePending(Map<String, int> marks) async {
      SharedPreferences.setMockInitialValues({});
      prefs = await SharedPreferences.getInstance();
      keys = nostr.Keys.generate();
      crypto = ReadStateCrypto.tryCreate(nsec: keys.nsec, pubkey: keys.public)!;
      session = _RefusingRelaySession();
      now = signedAt;
      final manager = create();
      marks.forEach(manager.markContextRead);
      session.timeOut = true;
      await manager.flush();
      expect((journal()['pending'] as Map), hasLength(1));
      manager.dispose(flushPending: false);
      session.timeOut = false;
      return session.attempts.single;
    }

    Map<String, int> publishedContexts() => mergeReadStateContexts([
      for (final event in session.retained.values)
        if (event.tags.first[1].startsWith(readStateDTagPrefix))
          decodeReadStateBlob(crypto.decrypt(event.content))!.contexts,
    ]);

    /// Leaves one signed follow or unread packet pending, as [leavePending]
    /// does for read positions.
    /// Every retained packet in the journal, of any kind.
    Map<Object?, Object?> retained() => {
      for (final field in ['pending', 'unreadPending', 'followPending'])
        ...?journal()[field] as Map?,
    };

    Future<NostrEvent> leaveRecordPending(
      Future<void> Function(ReadStateManager manager) act,
    ) async {
      SharedPreferences.setMockInitialValues({});
      prefs = await SharedPreferences.getInstance();
      keys = nostr.Keys.generate();
      crypto = ReadStateCrypto.tryCreate(nsec: keys.nsec, pubkey: keys.public)!;
      session = _RefusingRelaySession();
      now = signedAt;
      final manager = create();
      await manager.initialize();
      await act(manager);
      await manager.flush();
      expect(retained(), hasLength(1));
      manager.dispose(flushPending: false);
      session.timeOut = false;
      return session.attempts.last;
    }

    test('an expired follow packet is renewed and does not block later '
        'read positions', () async {
      final key = threadFollowKey('room-a', 'a' * 64);
      final pending = await leaveRecordPending((manager) async {
        session.timeOut = true;
        await manager.setThreadFollow('room-a', 'a' * 64, true);
      });
      final choice = decodeThreadFollowsBlob(
        crypto.decrypt(pending.content),
      )!.choices[key]!;
      now = signedAt + 3600;
      session.refuseCreatedAtBefore = now - 900;
      final restarted = create();
      await restarted.initialize();
      restarted.markContextRead('room-b', now - 10);
      await restarted.flush();

      expect(restarted.syncError, isNull);
      final successor = session.retained[pending.tags.first[1]]!;
      expect(successor.createdAt, greaterThan(pending.createdAt));
      // The original action stamp, not the renewal time.
      expect(
        decodeThreadFollowsBlob(
          crypto.decrypt(successor.content),
        )!.choices[key],
        choice,
      );
      expect(publishedContexts()['room-b'], now - 10);
      expect(retained(), isEmpty);
      expect(journal()['followCaptured'] ?? const {}, isEmpty);
      restarted.dispose(flushPending: false);
    });

    test('an expired unread packet is renewed and does not block later read '
        'positions', () async {
      final pending = await leaveRecordPending((manager) async {
        manager.markContextRead('room-a', signedAt - 100);
        await manager.flush();
        session.timeOut = true;
        expect(manager.markChannelUnread('room-a'), isTrue);
      });
      expect(pending.tags.first[1], startsWith(readStateUnreadDTagPrefix));
      now = signedAt + 3600;
      session.refuseCreatedAtBefore = now - 900;
      final restarted = create();
      await restarted.initialize();
      restarted.markContextRead('room-b', now - 10);
      await restarted.flush();

      expect(restarted.syncError, isNull);
      final successor = session.retained[pending.tags.first[1]]!;
      expect(successor.createdAt, greaterThan(pending.createdAt));
      expect(restarted.activeChannelOverrides, {'room-a'});
      expect(publishedContexts()['room-b'], now - 10);
      expect(retained(), isEmpty);
      restarted.dispose(flushPending: false);
    });

    test('an expired update with no covering copy is renewed', () async {
      final pending = await leavePending({
        'room-a': signedAt - 100,
        'room-b': signedAt - 50,
      });
      // A newer own update that holds only one of the pending marks.
      session.retained[pending.tags.first[1]] = _readStateEvent(
        pubkey: keys.public,
        crypto: crypto,
        clientId: journal()['clientId'] as String,
        slotId: pending.tags.first[1].substring(readStateDTagPrefix.length),
        contexts: {'room-a': signedAt - 100},
        createdAt: signedAt + 10,
      );
      now = signedAt + 3600;
      session.refuseCreatedAtBefore = now - 900;
      final restarted = create();
      await restarted.flush();

      expect(restarted.syncError, isNull);
      final successor = session.attempts.last;
      expect(successor.id, isNot(pending.id));
      expect(successor.createdAt, greaterThan(pending.createdAt));
      expect(publishedContexts(), {
        'room-a': signedAt - 100,
        'room-b': signedAt - 50,
      });
      expect((journal()['pending'] as Map), isEmpty);
      restarted.dispose(flushPending: false);
    });

    test('an expired update the relay already holds is retired', () async {
      final pending = await leavePending({'room-a': signedAt - 100});
      session.retained[pending.tags.first[1]] = pending;
      now = signedAt + 3600;
      session.refuseCreatedAtBefore = now - 900;
      final restarted = create();
      final attemptsBefore = session.attempts.length;
      await restarted.flush();

      expect(restarted.syncError, isNull);
      // Only the refused retry: nothing new to send.
      expect(session.attempts.length, attemptsBefore + 1);
      expect(session.attempts.last.id, pending.id);
      expect((journal()['pending'] as Map), isEmpty);
      restarted.dispose(flushPending: false);
    });

    test('a refusal from clock skew keeps the exact update', () async {
      final pending = await leavePending({'room-a': signedAt - 100});
      // Not old by this device's clock, so the device clock is wrong.
      now = signedAt + 60;
      session.refuseCreatedAtBefore = signedAt + 1;
      final restarted = create();
      await restarted.flush();

      expect(restarted.syncError, isA<ReadStateClockSkewError>());
      expect(session.attempts.last.toJson(), pending.toJson());
      final kept = (journal()['pending'] as Map).values.single as Map;
      expect(kept['id'], pending.id);
      restarted.dispose(flushPending: false);
    });
  });

  test('a snapshot failure inside a publish retries and sends the marks', () {
    fakeAsync((async) {
      SharedPreferences.setMockInitialValues({});
      late SharedPreferences prefs;
      SharedPreferences.getInstance().then((value) => prefs = value);
      async.flushMicrotasks();
      final keys = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keys.nsec,
        pubkey: keys.public,
      )!;
      final session = _FakeRelaySession();
      final relay = _FakeSignedEventRelay();
      final manager = ReadStateManager(
        pubkey: keys.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: session,
        signedEventRelay: relay,
        remoteEnabled: true,
        onChanged: () {},
        now: () => 2000,
      );
      manager.initialize();
      async.flushMicrotasks();
      expect(manager.syncError, isNull);

      manager.markContextRead('room', 1990);
      session.failNextFetch = true;
      async.elapse(const Duration(seconds: 5));
      expect(manager.syncError, isNotNull);
      expect(relay.submitCount, 0);

      // No other trigger: the backoff re-syncs, then the marks go out.
      async.elapse(const Duration(seconds: 15));
      expect(relay.submitCount, 1);
      expect(
        decodeReadStateBlob(crypto.decrypt(relay.contents.single))!.contexts,
        {'room': 1990},
      );
      expect(manager.syncError, isNull);
      manager.dispose(flushPending: false);
    });
  });

  ReadStateManager recoveryManager(
    FakeAsync async,
    _FakeRelaySession session,
    SignedEventRelay relay,
  ) {
    SharedPreferences.setMockInitialValues({});
    late SharedPreferences prefs;
    SharedPreferences.getInstance().then((value) => prefs = value);
    async.flushMicrotasks();
    final keys = nostr.Keys.generate();
    final manager = ReadStateManager(
      pubkey: keys.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: ReadStateCrypto.tryCreate(nsec: keys.nsec, pubkey: keys.public)!,
      relaySession: session,
      signedEventRelay: relay,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );
    manager.initialize();
    async.flushMicrotasks();
    return manager;
  }

  test('a read that recovers on the same socket sends the marks the retry '
      'would have', () {
    fakeAsync((async) {
      final session = _FakeRelaySession();
      final relay = _FakeSignedEventRelay();
      final manager = recoveryManager(async, session, relay);
      manager.markContextRead('room', 1990);
      session.failNextFetch = true;
      async.elapse(const Duration(seconds: 5));
      expect(manager.syncError, isNotNull);

      // Before the backoff fires, the live subscription is ready again and
      // its read succeeds: that read clears the notice and hands off the mark.
      session.statusListeners.last(RelaySubscriptionStatus.ready);
      async.flushMicrotasks();
      expect(manager.syncError, isNull);
      expect(relay.submitCount, 0);
      async.elapse(const Duration(seconds: 5));
      expect(relay.submitCount, 1);
      expect(manager.syncError, isNull);
      manager.dispose(flushPending: false);
    });
  });

  test('a failed read has one recovery owner, even with a mark waiting', () {
    fakeAsync((async) {
      final session = _FakeRelaySession()..failNextFetch = true;
      final relay = _FakeSignedEventRelay();
      final manager = recoveryManager(async, session, relay);
      expect(session.fetchCount, 1);
      manager.markContextRead('room', 1990);
      // The backoff's read and the mark's publish delay both end at 5 s.
      final gate = Completer<void>();
      session.fetchGate = gate.future;
      async.elapse(const Duration(seconds: 5));
      expect(session.fetchCount, 2);
      async.elapse(const Duration(seconds: 4));
      expect(session.fetchCount, 2);
      gate.complete();
      session.fetchGate = null;
      async.flushMicrotasks();
      expect(manager.syncError, isNull);
      // Recovered: the mark's publish reads once more for its own write.
      async.elapse(const Duration(seconds: 5));
      expect(relay.submitCount, 1);
      expect(session.fetchCount, 3);
      manager.dispose(flushPending: false);
    });
  });

  test(
    'an older read finishing its save cannot clear a newer read failure',
    () {
      fakeAsync((async) {
        final store = _GatedPrefsStore();
        SharedPreferencesStorePlatform.instance = store;
        SharedPreferences.resetStatic();
        addTearDown(() {
          SharedPreferences.resetStatic();
          SharedPreferences.setMockInitialValues({});
        });
        late SharedPreferences prefs;
        SharedPreferences.getInstance().then((value) => prefs = value);
        async.flushMicrotasks();
        final keys = nostr.Keys.generate();
        final session = _FakeRelaySession();
        final relay = _FakeSignedEventRelay();
        final manager = ReadStateManager(
          pubkey: keys.public,
          relayUrl: _relayUrl,
          prefs: prefs,
          crypto: ReadStateCrypto.tryCreate(
            nsec: keys.nsec,
            pubkey: keys.public,
          )!,
          relaySession: session,
          signedEventRelay: relay,
          remoteEnabled: true,
          onChanged: () {},
          now: () => 2000,
        );
        manager.initialize();
        async.flushMicrotasks();
        manager.markContextRead('room', 1990);
        // Read A, a resync, starts first; read B, an explicit flush, after it.
        final first = Completer<void>();
        session.fetchGate = first.future;
        session.statusListeners.last(RelaySubscriptionStatus.ready);
        async.flushMicrotasks();
        final second = Completer<void>();
        session.fetchGate = second.future;
        unawaited(manager.flush().catchError((Object _) {}));
        async.flushMicrotasks();
        final fetches = session.fetchCount;
        // A succeeds, then its journal save is held.
        store.gate = Completer<void>();
        first.complete();
        async.flushMicrotasks();
        // B fails during that save.
        session.failNextFetch = true;
        second.complete();
        async.flushMicrotasks();
        final failure = manager.syncError;
        expect(failure, isNotNull);
        session.fetchGate = null;
        store.gate!.complete();
        store.gate = null;
        async.flushMicrotasks();
        // B's error and its retry stand.
        expect(manager.syncError, same(failure));
        async.elapse(const Duration(seconds: 5));
        expect(session.fetchCount, greaterThan(fetches));
        manager.dispose(flushPending: false);
      });
    },
  );

  for (final failWrite in [false, true]) {
    test('an explicit flush reads at once, without waiting for the backoff '
        '(write fails: $failWrite)', () {
      fakeAsync((async) {
        final session = _FakeRelaySession()..failNextFetch = true;
        final relay = _ParkedSignedEventRelay(failFirst: failWrite);
        final manager = recoveryManager(async, session, relay);
        addTearDown(() => manager.dispose(flushPending: false));
        expect(manager.syncError, isNotNull);
        final fetches = session.fetchCount;
        manager.markContextRead('room', 1990);
        unawaited(manager.flush());
        async.flushMicrotasks();
        expect(session.fetchCount, fetches + 1);
        expect(relay.contents, hasLength(1));
        relay.release();
        async.flushMicrotasks();
        expect(manager.syncError, failWrite ? isNotNull : isNull);

        // The flush's read was the retry the backoff was waiting for, so
        // the backoff must not read again to retry the write.
        async.elapse(const Duration(seconds: 10));
        expect(session.fetchCount, fetches + 1);

        // A later read failure starts the backoff over at five seconds.
        session.failNextFetch = true;
        session.statusListeners.last(RelaySubscriptionStatus.ready);
        async.flushMicrotasks();
        final failedReads = session.fetchCount;
        async.elapse(const Duration(seconds: 5));
        expect(session.fetchCount, failedReads + 1);
      });
    });
  }

  test('an older send cannot clear a newer read failure', () {
    fakeAsync((async) {
      final session = _FakeRelaySession();
      final relay = _ParkedSignedEventRelay(failFirst: false);
      final manager = recoveryManager(async, session, relay);
      manager.markContextRead('room', 1990);
      async.elapse(const Duration(seconds: 5));
      expect(relay.contents, hasLength(1));
      session.failNextFetch = true;
      session.statusListeners.last(RelaySubscriptionStatus.ready);
      async.flushMicrotasks();
      final failure = manager.syncError;
      expect(failure, isNotNull);
      relay.release();
      async.flushMicrotasks();
      expect(manager.syncError, same(failure));
      manager.dispose(flushPending: false);
    });
  });

  test('a failed snapshot retries on a backoff timer', () {
    fakeAsync((async) {
      SharedPreferences.setMockInitialValues({});
      late SharedPreferences prefs;
      SharedPreferences.getInstance().then((value) => prefs = value);
      async.flushMicrotasks();
      final keys = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keys.nsec,
        pubkey: keys.public,
      )!;
      final session = _FakeRelaySession()..failNextFetch = true;
      var changes = 0;
      final manager = ReadStateManager(
        pubkey: keys.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: session,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () => changes++,
        now: () => 2000,
      );
      manager.initialize();
      async.flushMicrotasks();
      expect(session.fetchCount, 1);
      expect(manager.syncError, isNotNull);

      // Keep the relay failing for two minutes: reads retry, but on a
      // backoff, never in a hot loop.
      for (var second = 0; second < 120; second++) {
        session.failNextFetch = true;
        async.elapse(const Duration(seconds: 1));
      }
      final failedReads = session.fetchCount;
      expect(failedReads, greaterThan(2));
      expect(failedReads, lessThanOrEqualTo(30));
      expect(manager.syncError, isNotNull);

      // The relay recovers; the backoff (capped at five minutes) reads again.
      async.elapse(const Duration(minutes: 5));
      expect(session.fetchCount, greaterThan(failedReads));
      expect(manager.syncError, isNull);
      // Recovered: the retry timer is gone, so no further reads.
      final recoveredReads = session.fetchCount;
      async.elapse(const Duration(minutes: 30));
      expect(session.fetchCount, recoveredReads);
      expect(changes, greaterThan(0));
      manager.dispose(flushPending: false);
    });
  });

  test('message feedback survives restart but is never published', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keys = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keys.nsec,
      pubkey: keys.public,
    )!;
    final relay = _FakeSignedEventRelay();
    ReadStateManager create() => ReadStateManager(
      pubkey: keys.public,
      relayUrl: 'https://relay.example',
      prefs: prefs,
      crypto: crypto,
      relaySession: null,
      signedEventRelay: relay,
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );
    final manager = create();
    manager.markContextRead('msg:one', 100);
    manager.markContextRead('room', 90);
    await manager.flush();
    manager.dispose(flushPending: false);
    final restarted = create();
    expect(restarted.getEffectiveTimestamp('msg:one'), 100);
    for (final content in relay.contents) {
      expect(decodeReadStateBlob(crypto.decrypt(content))!.contexts, {
        'room': 90,
      });
    }
    restarted.dispose(flushPending: false);
  });

  test('signing waits for durable journal callback before sending', () async {
    final keys = nostr.Keys.generate();
    final session = _JournalRelaySession()..failSecond = false;
    final gate = Completer<void>();
    final relay = SignedEventRelay(session: session, nsec: keys.nsec);
    final send = relay.submit(
      kind: EventKind.readState,
      content: 'test',
      tags: const [],
      onSigned: (_) => gate.future,
    );
    await Future<void>.delayed(Duration.zero);
    expect(session.attempts, isEmpty);
    gate.completeError(StateError('disk failed'));
    await expectLater(send, throwsStateError);
    expect(session.attempts, isEmpty);
  });

  test('pending journal is scoped to its relay origin', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keys = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keys.nsec,
      pubkey: keys.public,
    )!;
    ReadStateManager create(String origin) => ReadStateManager(
      pubkey: keys.public,
      relayUrl: origin,
      prefs: prefs,
      crypto: crypto,
      relaySession: null,
      signedEventRelay: _FakeSignedEventRelay(),
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );
    final first = create('https://first.example');
    first.markContextRead('first-only', 100);
    await first.flush();
    first.dispose(flushPending: false);
    final second = create('https://second.example');
    expect(second.getEffectiveTimestamp('first-only'), isNull);
    second.dispose(flushPending: false);
  });

  test('readies during a held snapshot read share one more read', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final relay = _FakeRelaySession();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: relay,
      signedEventRelay: _FakeSignedEventRelay(),
      remoteEnabled: true,
      onChanged: () {},
    );
    await manager.initialize();

    // A ready starts a read and holds it; three more readies arrive.
    final gate = Completer<void>();
    relay.fetchGate = gate.future;
    relay.statusListeners.last(RelaySubscriptionStatus.ready);
    await Future<void>.delayed(Duration.zero);
    for (var i = 0; i < 3; i++) {
      relay.statusListeners.last(RelaySubscriptionStatus.ready);
    }
    relay.fetchGate = null;
    gate.complete();
    await pumpEventQueue();

    // The initial read, the held read, and one shared read after it.
    expect(relay.fetchCount, 3);
    expect(relay.subscribeCount, 1);
    expect(relay.liveSubscriptions, 1);

    manager.dispose();
    expect(relay.liveSubscriptions, 0);
  });

  test(
    'live subscription replays nothing and opens before the snapshot',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      final relay = _FakeRelaySession();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: relay,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
      );

      await manager.initialize();

      // The snapshot is the only read of stored blobs. A stored replay on the
      // live subscription re-downloaded every slot (megabytes) on each resume.
      expect(relay.subscribeFilters.single.limit, 0);
      // Opened before its snapshot, so the snapshot covers the gap.
      expect(relay.fetchCountAtSubscribe, [0]);
      expect(relay.fetchCount, 1);

      manager.dispose();
    },
  );

  test(
    'a mark published while the live subscription retries is read once it recovers',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      final relay = _FakeRelaySession();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: relay,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
      );
      await manager.initialize();
      expect(relay.fetchCount, 1);

      // The relay closes the REQ for a transient reason and the session
      // reopens it on the same socket. Meanwhile another device marks a
      // channel read; the reopened REQ (limit 0) never replays that mark.
      relay.statusListeners.last(RelaySubscriptionStatus.retrying);
      relay.historyEvents = [
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'desktop',
          slotId: 'desktop-slot',
          contexts: {'channel-1': 100},
          createdAt: 100,
        ),
      ];
      expect(manager.getEffectiveTimestamp('channel-1'), isNot(100));
      relay.statusListeners.last(RelaySubscriptionStatus.ready);
      await pumpEventQueue();

      expect(relay.fetchCount, 2);
      expect(manager.getEffectiveTimestamp('channel-1'), 100);

      manager.dispose();
    },
  );

  test(
    'a mark published before a slow cold-start REQ goes live is read then',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      final relay = _FakeRelaySession();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: relay,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
      );
      // Slow AUTH: subscribe returns on its fallback before the REQ is
      // registered, so the snapshot reads old state.
      await manager.initialize();
      expect(relay.fetchCount, 1);

      // Another device marks a channel read, then the REQ goes live. With
      // limit 0 it replays nothing.
      relay.historyEvents = [
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'desktop',
          slotId: 'desktop-slot',
          contexts: {'channel-1': 100},
          createdAt: 100,
        ),
      ];
      relay.statusListeners.last(RelaySubscriptionStatus.ready);
      await pumpEventQueue();

      expect(relay.fetchCount, 2);
      expect(manager.getEffectiveTimestamp('channel-1'), 100);

      manager.dispose();
    },
  );

  test('a failed late-ready read is retried by the next publish', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    fakeAsync((async) {
      final relay = _FakeRelaySession();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: relay,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
      );
      manager.initialize();
      async.flushMicrotasks();
      expect(relay.fetchCount, 1);

      // The REQ goes live late and its catch-up read fails.
      relay.historyEvents = [
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'desktop',
          slotId: 'desktop-slot',
          contexts: {'channel-1': 100},
          createdAt: 100,
        ),
      ];
      relay.failNextFetch = true;
      relay.statusListeners.last(RelaySubscriptionStatus.ready);
      async.flushMicrotasks();
      expect(relay.fetchCount, 2);
      expect(manager.getEffectiveTimestamp('channel-1'), isNot(100));

      async.elapse(const Duration(seconds: 5));
      expect(relay.fetchCount, 3);
      expect(manager.getEffectiveTimestamp('channel-1'), 100);
      manager.dispose(flushPending: false);
    });
  });

  test('a reconnect while the first snapshot downloads is not swallowed by the '
      'cold-start connect', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final subscribed = Completer<void>();
    final fetched = Completer<void>();
    final relay = _FakeRelaySession()
      ..readyOnSubscribe = true
      ..subscribeGate = subscribed.future
      ..fetchGate = fetched.future;
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: relay,
      signedEventRelay: _FakeSignedEventRelay(),
      remoteEnabled: true,
      onChanged: () {},
    );

    // The cold-start connect lands while the REQ waits for the socket.
    final initializing = manager.initialize();
    final coldStart = manager.reinitializeRemote();
    // The REQ goes live and the first snapshot starts downloading.
    relay.subscribeGate = null;
    subscribed.complete();
    await pumpEventQueue();
    final fetchesBefore = relay.fetchCount;
    expect(fetchesBefore, greaterThan(0));

    // The socket drops and reconnects during the download. Another device
    // marks a channel read meanwhile; the replayed REQ (limit 0) and the
    // snapshot already being downloaded both miss it.
    final reconnect = manager.reinitializeRemote();
    relay.statusListeners.last(RelaySubscriptionStatus.ready);
    relay.historyEvents = [
      _readStateEvent(
        pubkey: keychain.public,
        crypto: crypto,
        clientId: 'desktop',
        slotId: 'desktop-slot',
        contexts: {'channel-1': 100},
        createdAt: 100,
      ),
    ];
    relay.fetchGate = null;
    fetched.complete();
    await Future.wait([initializing, coldStart, reconnect]);
    await pumpEventQueue();

    expect(manager.getEffectiveTimestamp('channel-1'), 100);
    expect(relay.liveSubscriptions, 1);
    manager.dispose(flushPending: false);
  });

  test('a clean reconnect through the real session replays one REQ and reads '
      'the snapshot once, and a lost subscription is reopened', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final socket = _RecordingRelaySocket();
    final session = _SnapshotCountingSession()
      ..debugAttachSocketForTest(socket);
    List<String> reqIds() => [
      for (final message in socket.messages)
        if (message.first == 'REQ') message[1] as String,
    ];
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: session,
      signedEventRelay: _FakeSignedEventRelay(),
      remoteEnabled: true,
      onChanged: () {},
    );

    final initializing = manager.initialize();
    await pumpEventQueue();
    expect(reqIds(), ['l-1']);
    session.debugHandleMessage(['EOSE', 'l-1']);
    await initializing;
    expect(session.fetchCount, 1);

    // A reconnect: the provider's connected listener runs before the session
    // replays its live subscriptions on the new socket.
    socket.messages.clear();
    session.debugSupersedeConnection();
    final held = Completer<void>();
    session.fetchGate = held.future;
    final reconnecting = manager.reinitializeRemote();
    await pumpEventQueue();
    await session.debugReplayLiveSubscriptions();
    expect(reqIds(), ['l-1']);
    session.debugHandleMessage(['EOSE', 'l-1']);
    await pumpEventQueue();
    expect(session.fetchCount, 2);
    session.fetchGate = null;
    held.complete();
    await reconnecting;
    await pumpEventQueue();
    expect(session.fetchCount, 2);

    // A terminal CLOSED drops the subscription; the next reconnect opens a
    // new one and reads the snapshot.
    session.debugHandleMessage(['CLOSED', 'l-1', 'restricted: revoked']);
    socket.messages.clear();
    session.debugSupersedeConnection();
    final reopening = manager.reinitializeRemote();
    await pumpEventQueue();
    expect(reqIds(), ['l-2']);
    session.debugHandleMessage(['EOSE', 'l-2']);
    await reopening;
    expect(session.fetchCount, 3);
    manager.dispose(flushPending: false);
  });

  test('a reconnect through the real session replays the live REQ without a '
      'since bound, so an older-timestamp peer mark still arrives', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    final socket = _RecordingRelaySocket();
    final session = _SnapshotCountingSession()
      ..debugAttachSocketForTest(socket);
    List<Map<String, dynamic>> reqFilters() => [
      for (final message in socket.messages)
        if (message.first == 'REQ') message[2] as Map<String, dynamic>,
    ];
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto,
      relaySession: session,
      signedEventRelay: _FakeSignedEventRelay(),
      remoteEnabled: true,
      onChanged: () {},
    );

    final initializing = manager.initialize();
    await pumpEventQueue();
    session.debugHandleMessage(['EOSE', 'l-1']);
    await initializing;

    // A peer's mark arrives live, which would move a resume cursor.
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    session.debugHandleMessage([
      'EVENT',
      'l-1',
      signedBy(
        keychain,
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'desktop',
          slotId: 'desktop-slot',
          contexts: {'channel-1': now},
          createdAt: now,
        ),
      ).toJson(),
    ]);
    session.debugFlushEventBuffer();
    await pumpEventQueue();
    expect(manager.getEffectiveTimestamp('channel-1'), now);

    socket.messages.clear();
    session.debugSupersedeConnection();
    await session.debugReplayLiveSubscriptions();
    expect(reqFilters(), hasLength(1));
    expect(reqFilters().single['limit'], 0);
    expect(reqFilters().single.containsKey('since'), isFalse);
    session.debugHandleMessage(['EOSE', 'l-1']);
    await pumpEventQueue();

    // Another device publishes a mark stamped well before the last one,
    // which the relay accepts after the snapshot.
    session.debugHandleMessage([
      'EVENT',
      'l-1',
      signedBy(
        keychain,
        _readStateEvent(
          pubkey: keychain.public,
          crypto: crypto,
          clientId: 'phone',
          slotId: 'phone-slot',
          contexts: {'channel-2': now - 600},
          createdAt: now - 600,
        ),
      ).toJson(),
    ]);
    session.debugFlushEventBuffer();
    await pumpEventQueue();
    expect(manager.getEffectiveTimestamp('channel-2'), now - 600);
    manager.dispose(flushPending: false);
  });

  test(
    'an older snapshot finishing late keeps a newer failed read\'s retry',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      fakeAsync((async) {
        final relay = _FakeRelaySession();
        final manager = ReadStateManager(
          pubkey: keychain.public,
          relayUrl: _relayUrl,
          prefs: prefs,
          crypto: crypto,
          relaySession: relay,
          signedEventRelay: _FakeSignedEventRelay(),
          remoteEnabled: true,
          onChanged: () {},
        );
        manager.initialize();
        async.flushMicrotasks();
        expect(relay.fetchCount, 1);

        // A publish starts its snapshot, which is slow to download.
        final slow = Completer<void>();
        relay.fetchGate = slow.future;
        manager.markContextRead(
          'channel-2',
          DateTime.now().millisecondsSinceEpoch ~/ 1000,
        );
        async.elapse(const Duration(seconds: 5));
        expect(relay.fetchCount, 2);

        // Another device marks a channel read. The REQ goes live again and
        // its newer read fails.
        relay.fetchGate = null;
        relay.historyEvents = [
          _readStateEvent(
            pubkey: keychain.public,
            crypto: crypto,
            clientId: 'desktop',
            slotId: 'desktop-slot',
            contexts: {'channel-1': 100},
            createdAt: 100,
          ),
        ];
        relay.failNextFetch = true;
        relay.statusListeners.last(RelaySubscriptionStatus.ready);
        async.flushMicrotasks();
        expect(relay.fetchCount, 3);

        // The older snapshot then succeeds. It predates the mark, so the
        // newer failure still needs its retry.
        slow.complete();
        async.flushMicrotasks();
        expect(manager.getEffectiveTimestamp('channel-1'), isNot(100));

        async.elapse(const Duration(seconds: 5));
        expect(relay.fetchCount, 4);
        expect(manager.getEffectiveTimestamp('channel-1'), 100);
        manager.dispose(flushPending: false);
      });
    },
  );

  test('an older publish snapshot finishing late keeps a newer full basis '
      'for follow admission', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    )!;
    fakeAsync((async) {
      final relay = _FakeRelaySession();
      final manager = ReadStateManager(
        pubkey: keychain.public,
        relayUrl: _relayUrl,
        prefs: prefs,
        crypto: crypto,
        relaySession: relay,
        signedEventRelay: _FakeSignedEventRelay(),
        remoteEnabled: true,
        onChanged: () {},
      );
      manager.initialize();
      async.flushMicrotasks();

      // A publish cuts its snapshot while the account still has room.
      final slow = Completer<void>();
      relay.fetchGate = slow.future;
      manager.markContextRead(
        'channel-2',
        DateTime.now().millisecondsSinceEpoch ~/ 1000,
      );
      async.elapse(const Duration(seconds: 5));
      expect(relay.fetchCount, 2);

      // A newer refresh then finds the snapshot full.
      relay.fetchGate = null;
      relay.historyEvents = [
        for (var i = 0; i < readStateSnapshotMaxEvents; i++)
          NostrEvent(
            id: 'other-$i',
            pubkey: keychain.public,
            createdAt: 100,
            kind: EventKind.readState,
            tags: [
              ['d', 'other-$i'],
            ],
            content: '',
            sig: 'sig',
          ),
      ];
      relay.statusListeners.last(RelaySubscriptionStatus.ready);
      async.flushMicrotasks();
      expect(relay.fetchCount, 3);

      // The older snapshot must not restore room the account no longer has.
      slow.complete();
      async.flushMicrotasks();
      bool? followed;
      manager.setThreadFollow('channel-1', 'a' * 64, true).then((v) {
        followed = v;
      });
      async.flushMicrotasks();
      expect(followed, isFalse);
      expect(
        (manager.syncError as StateError?)?.message,
        threadFollowsFullMessage,
      );
      manager.dispose(flushPending: false);
    });
  });

  test(
    'a publish waits for a slow sync snapshot, and its failed read keeps its retry',
    () async {
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      final keychain = nostr.Keys.generate();
      final crypto = ReadStateCrypto.tryCreate(
        nsec: keychain.nsec,
        pubkey: keychain.public,
      )!;
      fakeAsync((async) {
        final relay = _FakeRelaySession();
        final signed = _FakeSignedEventRelay();
        final manager = ReadStateManager(
          pubkey: keychain.public,
          relayUrl: _relayUrl,
          prefs: prefs,
          crypto: crypto,
          relaySession: relay,
          signedEventRelay: signed,
          remoteEnabled: true,
          onChanged: () {},
        );
        manager.initialize();
        async.flushMicrotasks();
        expect(relay.fetchCount, 1);

        // The REQ goes live again and its sync snapshot is slow to download.
        final slow = Completer<void>();
        relay.fetchGate = slow.future;
        relay.statusListeners.last(RelaySubscriptionStatus.ready);
        async.flushMicrotasks();
        expect(relay.fetchCount, 2);

        // A mark's publish joins that read rather than starting another.
        relay.fetchGate = null;
        relay.failNextFetch = true;
        manager.markContextRead(
          'channel-2',
          DateTime.now().millisecondsSinceEpoch ~/ 1000,
        );
        async.elapse(const Duration(seconds: 5));
        expect(relay.fetchCount, 2);

        // That read then fails. The publish leaves it to the backoff, which
        // recovers and sends the mark.
        slow.complete();
        async.flushMicrotasks();
        expect(relay.fetchCount, 2);
        expect(manager.syncError, isNotNull);
        expect(signed.submitCount, 0);

        async.elapse(const Duration(minutes: 1));
        expect(relay.fetchCount, greaterThan(2));
        expect(signed.submitCount, 1);
        expect(manager.syncError, isNull);
        manager.dispose(flushPending: false);
      });
    },
  );

  test('remote read-state rollback is ignored', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final keychain = nostr.Keys.generate();
    final crypto = ReadStateCrypto.tryCreate(
      nsec: keychain.nsec,
      pubkey: keychain.public,
    );
    final relay = _FakeRelaySession();
    final manager = ReadStateManager(
      pubkey: keychain.public,
      relayUrl: _relayUrl,
      prefs: prefs,
      crypto: crypto!,
      relaySession: relay,
      signedEventRelay: _FakeSignedEventRelay(),
      remoteEnabled: true,
      onChanged: () {},
      now: () => 2000,
    );

    relay.historyEvents = [
      _readStateEvent(
        pubkey: keychain.public,
        crypto: crypto,
        clientId: 'remote-client',
        slotId: 'remote-slot',
        contexts: {'channel-1': 100},
        createdAt: 100,
      ),
      _readStateEvent(
        pubkey: keychain.public,
        crypto: crypto,
        clientId: 'remote-client',
        slotId: 'remote-slot',
        contexts: {'channel-1': 50},
        createdAt: 110,
      ),
    ];

    await manager.initialize();

    expect(manager.getEffectiveTimestamp('channel-1'), 100);
  });
}

class _SubmittedEvent {
  final int kind;
  final List<List<String>> tags;

  const _SubmittedEvent({required this.kind, required this.tags});
}

/// Build a stub NostrEvent for tests that just need a "ack" return value.
NostrEvent _stubAckEvent() => const NostrEvent(
  id: 'stub',
  pubkey: '',
  createdAt: 0,
  kind: 0,
  tags: [],
  content: '',
  sig: '',
);

/// The real session, with the snapshot's HTTP read replaced by a counter.
class _SnapshotCountingSession extends RelaySessionNotifier {
  int fetchCount = 0;
  Future<void>? fetchGate;

  @override
  Future<ReadStateRead> fetchReadStateSnapshot({
    Duration timeout = const Duration(seconds: 8),
    ReadStateCursor? after,
    void Function()? onCompleteQuery,
  }) async => (events: await _fakeSnapshotEvents(), cursor: null, delta: false);

  Future<List<NostrEvent>> _fakeSnapshotEvents() async {
    fetchCount++;
    await fetchGate;
    return [];
  }
}

class _RecordingRelaySocket extends RelaySocket {
  _RecordingRelaySocket()
    : super(
        wsUrl: 'wss://relay.example',
        nsec: null,
        onMessage: (_) {},
        onConnected: () {},
        onDisconnected: (_) {},
      );

  final List<List<dynamic>> messages = [];

  @override
  void send(List<dynamic> payload) => messages.add(payload);

  @override
  void dispose() {}
}

class _FakeSignedEventRelay implements SignedEventRelay {
  final Completer<_SubmittedEvent> submitted = Completer<_SubmittedEvent>();
  final List<String> contents = [];
  // The unread records among [contents].
  final List<String> unreadContents = [];
  int submitCount = 0;

  @override
  String? get pubkey => null;

  @override
  Future<NostrEvent> submit({
    required int kind,
    required String content,
    required List<List<String>> tags,
    int? createdAt,
    FutureOr<void> Function(NostrEvent event)? onSigned,
    Future<bool> Function()? mayPublish,
  }) async {
    submitCount++;
    contents.add(content);
    if (tags.any((tag) => tag.length >= 2 && tag[1] == readStateUnreadTag)) {
      unreadContents.add(content);
    }
    if (!submitted.isCompleted) {
      submitted.complete(_SubmittedEvent(kind: kind, tags: tags));
    }
    return _stubAckEvent();
  }
}

/// Holds the first submit until [release], then fails it if [failFirst].
class _ParkedSignedEventRelay implements SignedEventRelay {
  _ParkedSignedEventRelay({required this.failFirst});

  final bool failFirst;
  final List<String> contents = [];
  final Completer<void> _parked = Completer<void>();

  void release() => _parked.complete();

  @override
  String? get pubkey => null;

  @override
  Future<NostrEvent> submit({
    required int kind,
    required String content,
    required List<List<String>> tags,
    int? createdAt,
    FutureOr<void> Function(NostrEvent event)? onSigned,
    Future<bool> Function()? mayPublish,
  }) async {
    contents.add(content);
    if (contents.length == 1) {
      await _parked.future;
      if (failFirst) throw Exception('relay timeout');
    }
    return _stubAckEvent();
  }
}

class _UnsupportedKindSignedEventRelay implements SignedEventRelay {
  int submitCount = 0;

  @override
  String? get pubkey => null;

  @override
  Future<NostrEvent> submit({
    required int kind,
    required String content,
    required List<List<String>> tags,
    int? createdAt,
    FutureOr<void> Function(NostrEvent event)? onSigned,
    Future<bool> Function()? mayPublish,
  }) async {
    submitCount++;
    throw Exception('restricted: unknown event kind');
  }
}

class _MissingScopeSignedEventRelay implements SignedEventRelay {
  int submitCount = 0;

  @override
  String? get pubkey => null;

  @override
  Future<NostrEvent> submit({
    required int kind,
    required String content,
    required List<List<String>> tags,
    int? createdAt,
    FutureOr<void> Function(NostrEvent event)? onSigned,
    Future<bool> Function()? mayPublish,
  }) async {
    submitCount++;
    throw Exception('missing users:write');
  }
}

NostrEvent _readStateEvent({
  required String pubkey,
  required ReadStateCrypto crypto,
  required String clientId,
  required String slotId,
  required Map<String, int> contexts,
  required int createdAt,
  // Extra raw wire entries, such as values that are not valid timestamps.
  Map<String, Object?> rawContexts = const {},
  int version = 1,
  // The version-2 unread record instead of read positions.
  bool unread = false,
}) {
  final blob = ReadStateBlob(clientId: clientId, contexts: contexts).toJson();
  blob['v'] = unread ? 2 : version;
  blob['contexts'] = <String, Object?>{...contexts, ...rawContexts};
  return NostrEvent(
    id: 'event-$clientId-$createdAt',
    pubkey: pubkey,
    createdAt: createdAt,
    kind: EventKind.readState,
    tags: unread
        ? [
            ['d', '$readStateUnreadDTagPrefix${_unreadSlot(slotId)}'],
            ['t', readStateUnreadTag],
          ]
        : [
            ['d', '$readStateDTagPrefix$slotId'],
            ['t', 'read-state'],
          ],
    content: crypto.encrypt(jsonEncode(blob)),
    sig: 'sig',
  );
}

class _FakeRelaySession extends RelaySessionNotifier {
  List<NostrEvent> historyEvents = [];
  Future<void>? fetchGate;
  bool failNextFetch = false;
  Object? fetchError;
  int fetchCount = 0;
  int subscribeCount = 0;
  int liveSubscriptions = 0;
  final List<NostrFilter> fetchFilters = [];
  final List<NostrFilter> subscribeFilters = [];
  final List<int> fetchCountAtSubscribe = [];

  @override
  Future<ReadStateRead> fetchReadStateSnapshot({
    Duration timeout = const Duration(seconds: 8),
    ReadStateCursor? after,
    void Function()? onCompleteQuery,
  }) async => (events: await _fakeSnapshotEvents(), cursor: null, delta: false);

  Future<List<NostrEvent>> _fakeSnapshotEvents() =>
      fetchHistory(const NostrFilter(kinds: [30078]));

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    fetchCount++;
    fetchFilters.add(filter);
    // The snapshot is cut when requested; marks published while it
    // downloads are not in it.
    final events = historyEvents;
    await fetchGate;
    if (failNextFetch) {
      failNextFetch = false;
      throw TimeoutException('history timed out');
    }
    if (fetchError case final error?) throw error;
    return events;
  }

  final List<void Function(RelaySubscriptionStatus)> statusListeners = [];

  @override
  Future<void Function()> subscribeWithStatus(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
    required void Function(RelaySubscriptionStatus status) onStatusChanged,
    bool resumeSince = true,
  }) async {
    statusListeners.add(onStatusChanged);
    // Holds subscribe, as a REQ waits for the socket before it goes live.
    await subscribeGate;
    final unsubscribe = subscribe(filter, onEvent, onClosed: onClosed);
    if (readyOnSubscribe) onStatusChanged(RelaySubscriptionStatus.ready);
    return unsubscribe;
  }

  Future<void>? subscribeGate;

  /// Reports ready before subscribe returns, as the relay's EOSE does.
  bool readyOnSubscribe = false;

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async {
    subscribeCount++;
    subscribeFilters.add(filter);
    fetchCountAtSubscribe.add(fetchCount);
    liveSubscriptions++;
    var open = true;
    return () {
      if (open) liveSubscriptions--;
      open = false;
    };
  }
}

class _JournalRelaySession extends _FakeRelaySession {
  final attempts = <NostrEvent>[];
  final retained = <String, NostrEvent>{};
  bool failSecond = true;

  @override
  Future<List<NostrEvent>> _fakeSnapshotEvents() async =>
      retained.values.toList();

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async {
    attempts.add(event);
    final slot = event.tags.firstWhere((tag) => tag.first == 'd')[1];
    retained[slot] = event;
    if (failSecond && attempts.length == 2) {
      throw TimeoutException('Accepted but acknowledgement lost');
    }
    return event;
  }
}

/// A conforming 32-lowercase-hex unread slot named after [name].
String _unreadSlot(String name) => name.codeUnits
    .map((c) => c.toRadixString(16))
    .join()
    .padRight(32, '0')
    .substring(0, 32);

/// Stores what it accepts. [timeOut] drops the reply after storing nothing,
/// and [refuseCreatedAtBefore] refuses older events the way the relay
/// refuses timestamps outside its window.
class _RefusingRelaySession extends _FakeRelaySession {
  final attempts = <NostrEvent>[];
  final retained = <String, NostrEvent>{};
  bool timeOut = false;
  int refuseCreatedAtBefore = 0;

  @override
  Future<List<NostrEvent>> _fakeSnapshotEvents() async =>
      retained.values.toList();

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async {
    attempts.add(event);
    if (timeOut) throw TimeoutException('No acknowledgement');
    if (event.createdAt < refuseCreatedAtBefore) {
      throw Exception('invalid: event timestamp too far from server time');
    }
    retained[event.tags.firstWhere((tag) => tag.first == 'd')[1]] = event;
    return event;
  }
}

class _GatedPrefsStore extends InMemorySharedPreferencesStore {
  _GatedPrefsStore() : super.empty();

  Completer<void>? gate;

  @override
  Future<bool> setValue(String valueType, String key, Object value) async {
    if (key.contains('nip-rs.journal') && gate != null) await gate!.future;
    return super.setValue(valueType, key, value);
  }
}
