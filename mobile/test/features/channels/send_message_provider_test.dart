import 'dart:async';
import 'dart:io';
import 'package:buzz/features/channels/queued_event_journal.dart';

import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/send_message_provider.dart';
import 'package:buzz/features/channels/composer_send_origin.dart';
import 'package:buzz/shared/outbox/text_outbox_store.dart';
import 'package:buzz/shared/relay/relay.dart';

void main() {
  test(
    'retry publishes the journaled signature after a lost acknowledgement',
    () async {
      final nsec = nostr.Keys.generate().nsec;
      NostrEvent? saved;
      Future<void> attempt(_PendingPublishRelaySession session) {
        final sender = SendMessage(
          signedEventRelay: SignedEventRelay(session: session, nsec: nsec),
          fetchMembers: (_) async => const [],
          readUserCache: () => const {},
          addLocalMessage: (_, _) {},
          completeLocalMessage: (_, _) {},
          removeLocalMessage: (_, _) {},
        );
        return QueuedEventJournal(saved, (event) async {
          expect(saved, isNull);
          saved = event;
        }).run(() => sender(channelId: _channelId, content: 'retry me'));
      }

      final first = _PendingPublishRelaySession();
      final failed = attempt(first);
      await first.published;
      expect(saved?.toJson(), first.event.toJson());
      first.reject();
      await expectLater(failed, throwsException);
      final second = _PendingPublishRelaySession();
      final retried = attempt(second);
      await second.published;
      expect(second.event.toJson(), first.event.toJson());
      second.accept();
      await retried;
      final expired = _PendingPublishRelaySession();
      final uncertain = attempt(expired);
      await expired.published;
      expired.reject('invalid: event timestamp too far from server time');
      await expectLater(uncertain, throwsA(isA<QueuedDeliveryUnconfirmed>()));
      expect(expired.event.id, saved!.id);
    },
  );

  test(
    'adds the signed message locally before relay acknowledgement',
    () async {
      final session = _PendingPublishRelaySession();
      final localMessages = <NostrEvent>[];
      final removedIds = <String>[];
      final completedIds = <String>[];
      final animatedIds = <String>[];
      final send = SendMessage(
        signedEventRelay: SignedEventRelay(
          session: session,
          nsec: nostr.Keys.generate().nsec,
        ),
        fetchMembers: (_) async => const [],
        readUserCache: () => const {},
        addLocalMessage: (_, event) => localMessages.add(event),
        markLocalMessageForAnimation: (_, eventId) => animatedIds.add(eventId),
        completeLocalMessage: (_, eventId) => completedIds.add(eventId),
        removeLocalMessage: (_, eventId) => removedIds.add(eventId),
      );

      final result = send(channelId: _channelId, content: 'hello');
      await session.published;

      expect(localMessages, hasLength(1));
      expect(localMessages.single.id, session.event.id);
      expect(localMessages.single.content, 'hello');
      expect(localMessages.single.channelId, _channelId);
      expect(animatedIds, [localMessages.single.id]);
      expect(removedIds, isEmpty);

      session.accept();
      await result;
      expect(completedIds, [localMessages.single.id]);
      expect(removedIds, isEmpty);
    },
  );

  test('rolls back the signed local message when publish fails', () async {
    final session = _PendingPublishRelaySession();
    final localMessages = <NostrEvent>[];
    final completedIds = <String>[];
    final removedIds = <String>[];
    final send = SendMessage(
      signedEventRelay: SignedEventRelay(
        session: session,
        nsec: nostr.Keys.generate().nsec,
      ),
      fetchMembers: (_) async => const [],
      readUserCache: () => const {},
      addLocalMessage: (_, event) => localMessages.add(event),
      completeLocalMessage: (_, eventId) => completedIds.add(eventId),
      removeLocalMessage: (_, eventId) => removedIds.add(eventId),
    );

    final result = send(channelId: _channelId, content: 'hello');
    await session.published;
    session.reject();

    await expectLater(result, throwsException);
    expect(completedIds, isEmpty);
    expect(removedIds, [localMessages.single.id]);
  });

  for (final outcome in [
    'disconnected',
    'lost ack',
    'timeout',
    'disk failure',
  ]) {
    test(
      'connection fallback retains the correct text and event: $outcome',
      () async {
        final directory = await Directory.systemTemp.createTemp(
          'send-fallback',
        );
        addTearDown(() => directory.delete(recursive: true));
        final outbox = TextOutboxStore(directory: () async => directory);
        addTearDown(outbox.close);
        final session = _PendingPublishRelaySession();
        final keys = nostr.Keys.generate();
        final scope = (communityId: 'community', pubkey: keys.public);
        final local = <NostrEvent>[];
        final removed = <String>[];
        final send = SendMessage(
          signedEventRelay: SignedEventRelay(session: session, nsec: keys.nsec),
          fetchMembers: (_) async => const [],
          readUserCache: () => const {},
          addLocalMessage: (_, event) => local.add(event),
          completeLocalMessage: (_, _) =>
              fail('Publish has no acknowledgement'),
          removeLocalMessage: (_, id) => removed.add(id),
        );
        final result = ComposerSendOrigin.uponLocalInsertion(
          () {},
          () => send(channelId: _channelId, content: 'send this'),
          connectionFallback: (event) async {
            expect(removed, isEmpty);
            if (outcome == 'disk failure') {
              throw StateError('Outbox unavailable');
            }
            await outbox.enqueue(scope, 'local-row', (
              channelId: _channelId,
              parentId: null,
              rootId: null,
              text: 'send this',
              content: 'send this',
              recipients: const [],
              tags: const [],
              implicitSoloAgent: null,
              personal: false,
            ), possiblySent: event);
          },
        );
        await session.published;
        expect(local.single.toJson(), session.event.toJson());
        session.reject(switch (outcome) {
          'disconnected' => RelayNotConnectedError(),
          'timeout' => RelayAckTimeoutError('no ack'),
          _ => RelayAckLostError(),
        });
        if (outcome == 'disk failure') {
          await expectLater(result, throwsStateError);
          expect(removed, [session.event.id]);
          expect(await outbox.list(scope), isEmpty);
        } else {
          await result;
          final row = (await outbox.list(scope)).single;
          expect(row.draft.text, 'send this');
          expect(
            row.signedEvent?.toJson(),
            outcome == 'disconnected' ? isNull : session.event.toJson(),
          );
          // The saved send shows as its Pending row, not as a bubble.
          expect(removed, [session.event.id]);
        }
      },
    );
  }

  test('a journaled send after a lost acknowledgement stays in its own '
      'journal', () async {
    final session = _PendingPublishRelaySession();
    final keys = nostr.Keys.generate();
    NostrEvent? journaled;
    final fallbacks = <NostrEvent?>[];
    final removed = <String>[];
    final send = SendMessage(
      signedEventRelay: SignedEventRelay(session: session, nsec: keys.nsec),
      fetchMembers: (_) async => const [],
      readUserCache: () => const {},
      addLocalMessage: (_, _) {},
      completeLocalMessage: (_, _) {},
      removeLocalMessage: (_, id) => removed.add(id),
    );
    final result = ComposerSendOrigin.uponLocalInsertion(
      () {},
      () => QueuedEventJournal(
        null,
        (event) async => journaled = event,
      ).run(() => send(channelId: _channelId, content: 'solo follow-up')),
      connectionFallback: (event) async => fallbacks.add(event),
    );
    await session.published;
    session.reject(RelayAckLostError());

    await expectLater(result, throwsA(isA<RelayAckLostError>()));
    expect(fallbacks, isEmpty);
    expect(journaled?.toJson(), session.event.toJson());
    expect(removed, [session.event.id]);
  });

  test('final signed event addresses the current DM agent member', () async {
    final session = _PendingPublishRelaySession();
    final signingKey = nostr.Keys.generate().nsec;
    final sender = nostr.Keys(
      nostr.Nip19.decode(payload: signingKey).data,
    ).public;
    final staleAgent = 'a' * 64;
    final activeAgent = 'c' * 64;
    final human = 'b' * 64;
    final send = SendMessage(
      signedEventRelay: SignedEventRelay(session: session, nsec: signingKey),
      fetchMembers: (_) async => [
        _member(sender),
        _member(activeAgent),
        _member(human),
      ],
      readUserCache: () => const {},
      addLocalMessage: (_, _) {},
      completeLocalMessage: (_, _) {},
      removeLocalMessage: (_, _) {},
    );

    final result = send(
      channelId: _channelId,
      content: 'hello without a visible mention',
      // Metadata still names the replaced agent. Delivery must follow the
      // authoritative current membership snapshot instead.
      channel: _dmChannel([sender, staleAgent, human]),
      mentionPubkeys: const [],
    );
    await session.published;

    expect(session.event.content, 'hello without a visible mention');
    expect(session.event.tags.where((tag) => tag.first == 'p').toList(), [
      ['p', activeAgent],
      ['p', human],
    ]);

    session.accept();
    await result;
  });

  test(
    'addresses an agent the relay just added, ahead of the roster',
    () async {
      final session = _PendingPublishRelaySession();
      final signingKey = nostr.Keys.generate().nsec;
      final sender = nostr.Keys(
        nostr.Nip19.decode(payload: signingKey).data,
      ).public;
      final human = 'b' * 64;
      final joined = 'c' * 64;
      final send = SendMessage(
        signedEventRelay: SignedEventRelay(session: session, nsec: signingKey),
        // The membership read lags the add.
        fetchMembers: (_) async => [_member(sender), _member(human)],
        readUserCache: () => const {},
        addLocalMessage: (_, _) {},
        completeLocalMessage: (_, _) {},
        removeLocalMessage: (_, _) {},
      );

      final result = withConfirmedDmMembers(
        [joined],
        () => send(
          channelId: _channelId,
          content: 'hello agent',
          channel: _dmChannel([sender, human]),
          mentionPubkeys: [joined],
        ),
      );
      await session.published;

      expect(session.event.tags.where((tag) => tag.first == 'p').toList(), [
        ['p', joined],
        ['p', human],
      ]);

      session.accept();
      await result;
    },
  );

  test('final signed event addresses a human DM recipient', () async {
    final session = _PendingPublishRelaySession();
    final signingKey = nostr.Keys.generate().nsec;
    final sender = nostr.Keys(
      nostr.Nip19.decode(payload: signingKey).data,
    ).public;
    final human = 'b' * 64;
    final send = SendMessage(
      signedEventRelay: SignedEventRelay(session: session, nsec: signingKey),
      fetchMembers: (_) async => [_member(sender), _member(human)],
      readUserCache: () => const {},
      addLocalMessage: (_, _) {},
      completeLocalMessage: (_, _) {},
      removeLocalMessage: (_, _) {},
    );

    final result = send(
      channelId: _channelId,
      content: 'hello human',
      channel: _dmChannel([sender, human]),
      mentionPubkeys: const [],
    );
    await session.published;

    expect(session.event.tags.where((tag) => tag.first == 'p').toList(), [
      ['p', human],
    ]);

    session.accept();
    await result;
  });

  test(
    'falls back to metadata DM recipients when membership is empty',
    () async {
      final session = _PendingPublishRelaySession();
      final signingKey = nostr.Keys.generate().nsec;
      final sender = nostr.Keys(
        nostr.Nip19.decode(payload: signingKey).data,
      ).public;
      final recipient = 'b' * 64;
      final send = SendMessage(
        signedEventRelay: SignedEventRelay(session: session, nsec: signingKey),
        fetchMembers: (_) async => const [],
        readUserCache: () => const {},
        addLocalMessage: (_, _) {},
        completeLocalMessage: (_, _) {},
        removeLocalMessage: (_, _) {},
      );

      final result = send(
        channelId: _channelId,
        content: 'hello from an unavailable roster',
        channel: _dmChannel([sender, recipient]),
        mentionPubkeys: const [],
      );
      await session.published;

      expect(session.event.tags.where((tag) => tag.first == 'p').toList(), [
        ['p', recipient],
      ]);

      session.accept();
      await result;
    },
  );

  test('falls back to metadata DM recipients when membership fails', () async {
    final session = _PendingPublishRelaySession();
    final signingKey = nostr.Keys.generate().nsec;
    final sender = nostr.Keys(
      nostr.Nip19.decode(payload: signingKey).data,
    ).public;
    final recipientOne = 'b' * 64;
    final recipientTwo = 'c' * 64;
    final send = SendMessage(
      signedEventRelay: SignedEventRelay(session: session, nsec: signingKey),
      fetchMembers: (_) async => throw StateError('membership unavailable'),
      readUserCache: () => const {},
      addLocalMessage: (_, _) {},
      completeLocalMessage: (_, _) {},
      removeLocalMessage: (_, _) {},
    );

    final result = send(
      channelId: _channelId,
      content: 'hello group',
      channel: _dmChannel([sender, recipientOne, recipientTwo]),
      mentionPubkeys: [recipientOne.toUpperCase()],
    );
    await session.published;

    expect(session.event.tags.where((tag) => tag.first == 'p').toList(), [
      ['p', recipientOne],
      ['p', recipientTwo],
    ]);

    session.accept();
    await result;
  });

  test('cancels delivery after the active community changes', () async {
    final container = ProviderContainer();
    addTearDown(container.dispose);
    container
        .read(relayConfigProvider.notifier)
        .update(baseUrl: 'https://first.example');
    final send = container.read(sendMessageProvider);

    container
        .read(relayConfigProvider.notifier)
        .update(baseUrl: 'https://second.example');

    await expectLater(
      send(channelId: _channelId, content: 'old community draft'),
      throwsA(
        isA<StateError>().having(
          (error) => error.message,
          'message',
          contains('active community changed'),
        ),
      ),
    );
  });
}

const _channelId = '11111111-1111-4111-8111-111111111111';

Channel _dmChannel(List<String> participantPubkeys) => Channel(
  id: _channelId,
  name: 'DM',
  channelType: 'dm',
  visibility: 'private',
  description: '',
  createdBy: participantPubkeys.first,
  createdAt: DateTime(2025),
  memberCount: participantPubkeys.length,
  participantPubkeys: participantPubkeys,
  isMember: true,
);

ChannelMember _member(String pubkey, {String role = 'member'}) =>
    ChannelMember(pubkey: pubkey, role: role, joinedAt: DateTime(2025));

class _PendingPublishRelaySession extends RelaySessionNotifier {
  final Completer<NostrEvent> _result = Completer<NostrEvent>();
  final Completer<void> _published = Completer<void>();
  late NostrEvent event;

  Future<void> get published => _published.future;

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) {
    this.event = event;
    _published.complete();
    return _result.future;
  }

  void accept() => _result.complete(event);

  final queries = <List<NostrFilter>>[];
  var stored = <NostrEvent>[];

  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    queries.add(filters);
    return stored;
  }

  void reject([Object reason = 'relay rejected event']) =>
      _result.completeError(reason is String ? Exception(reason) : reason);
}
