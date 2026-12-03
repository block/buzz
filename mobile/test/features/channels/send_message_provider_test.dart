import 'package:buzz/shared/profile/user_profile.dart';
import 'dart:async';
import 'package:buzz/features/channels/queued_event_journal.dart';

import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/send_message_provider.dart';
import 'package:buzz/features/channels/timeline_message.dart';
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
        }).run(
          () => sender(
            channelId: _channelId,
            content: saved?.content ?? '/me retries',
            mediaTags:
                saved?.tags.where((tag) => tag.first == 'treatment').toList() ??
                const [],
          ),
        );
      }

      final first = _PendingPublishRelaySession();
      final failed = attempt(first);
      await first.published;
      expect(saved?.toJson(), first.event.toJson());
      expect(first.event.tags, contains(equals(['treatment', 'action'])));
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
      final keys = nostr.Keys.generate();
      final send = SendMessage(
        signedEventRelay: SignedEventRelay(session: session, nsec: keys.nsec),
        fetchMembers: (_) async => const [],
        readUserCache: () => {
          keys.public: UserProfile(pubkey: keys.public, displayName: 'Alex'),
        },
        addLocalMessage: (_, event) => localMessages.add(event),
        markLocalMessageForAnimation: (_, eventId) => animatedIds.add(eventId),
        completeLocalMessage: (_, eventId) => completedIds.add(eventId),
        removeLocalMessage: (_, eventId) => removedIds.add(eventId),
      );

      const content = '/me  waves 🐝\nand sits down  ';
      final result = send(channelId: _channelId, content: content);
      await session.published;

      expect(localMessages, hasLength(1));
      expect(localMessages.single.id, session.event.id);
      const fallback = 'Alex waves 🐝\nand sits down';
      expect(localMessages.single.content, fallback);
      expect(
        localMessages.single.tags,
        contains(equals(['treatment', 'action'])),
      );
      expect(localMessages.single.channelId, _channelId);
      expect(session.event.kind, EventKind.streamMessage);
      final wire = session.event.toJson();
      // An ordinary Nostr reader needs no narration-aware decoder or tags.
      expect(nostr.Event.fromMap(wire, verify: true).content, fallback);
      final displayed = formatTimeline(localMessages).single;
      expect(displayed.action, fallback);
      expect(displayed.content, fallback);
      expect(session.event.toJson(), wire);
      expect(
        () => nostr.Event.fromMap(session.event.toJson(), verify: true),
        returnsNormally,
      );
      expect(animatedIds, [localMessages.single.id]);
      expect(removedIds, isEmpty);

      session.accept();
      await result;
      expect(completedIds, [localMessages.single.id]);
      expect(removedIds, isEmpty);
    },
  );

  test(
    'does not expand an older signed queued slash message after upgrade',
    () async {
      final keys = nostr.Keys.generate();
      final saved = NostrEvent.fromJson(
        nostr.Event.from(
          kind: EventKind.streamMessage,
          content: '/me waves',
          tags: [
            ['h', _channelId],
          ],
          secretKey: nostr.Nip19.decode(payload: keys.nsec).data,
        ).toMap(),
      );
      final relay = _PendingPublishRelaySession();
      final send = SendMessage(
        signedEventRelay: SignedEventRelay(session: relay, nsec: keys.nsec),
        fetchMembers: (_) async => const [],
        readUserCache: () => {
          keys.public: UserProfile(pubkey: keys.public, displayName: 'Renamed'),
        },
        addLocalMessage: (_, _) {},
        completeLocalMessage: (_, _) {},
        removeLocalMessage: (_, _) {},
      );
      final result = QueuedEventJournal(
        saved,
        (_) async => fail('An existing signature must be reused'),
      ).run(() => send(channelId: _channelId, content: saved.content));
      await relay.published;
      expect(relay.event.toJson(), saved.toJson());
      relay.accept();
      await result;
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

  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async => [];
  void reject([String reason = 'relay rejected event']) =>
      _result.completeError(Exception(reason));
}
