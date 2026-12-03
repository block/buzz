import 'dart:async';
import 'dart:io';

import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/channel_messages_provider.dart';
import 'package:buzz/features/channels/local_message_send_animation_provider.dart';
import 'package:buzz/features/channels/send_message_provider.dart';
import 'package:buzz/features/channels/text_outbox_delivery.dart';
import 'package:buzz/shared/crypto/event_signing.dart';
import 'package:buzz/shared/outbox/text_outbox_store.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:path/path.dart' as p;
import 'package:sqlite3/sqlite3.dart';

final _keys = nostr.Keys.generate();
final _scope = (communityId: 'first-community', pubkey: _keys.public);
final _otherCommunity = (communityId: 'other-community', pubkey: _keys.public);
final _otherSigner = (communityId: 'first-community', pubkey: 'f' * 64);
final _reference = 'b' * 64;
const _expired = 'invalid: event timestamp too far from server time';

TextOutboxDraft _draft(
  String text, {
  String channelId = 'channel',
  List<String> recipients = const [],
}) => (
  channelId: channelId,
  parentId: 'parent',
  rootId: 'root',
  text: text,
  content: text,
  recipients: recipients,
  tags: [
    ['mention', _reference],
  ],
  personal: false,
  implicitSoloAgent: null,
);

/// Signs [draft] as delivery would have, [age] ago.
NostrEvent _sign(
  TextOutboxDraft draft, {
  String? content,
  Duration age = Duration.zero,
  List<List<String>> identity = const [],
}) => NostrEvent.fromJson(
  signNostrEvent(
    kind: EventKind.streamMessage,
    content: content ?? draft.content,
    tags: [
      ['h', draft.channelId],
      ['e', draft.rootId!, '', 'root'],
      ['e', draft.parentId!, '', 'reply'],
      ['mention', _reference],
      ...identity,
    ],
    secretKey: _keys.secret,
    createdAt: DateTime.now().subtract(age).millisecondsSinceEpoch ~/ 1000,
  ).toMap(),
);

/// The relay boundary. Each publish takes the next scripted outcome: null
/// stores and accepts the event, anything else is thrown.
class _Relay extends RelaySessionNotifier {
  _Relay([List<Object?> outcomes = const []]) : outcomes = [...outcomes];

  final List<Object?> outcomes;
  final published = <NostrEvent>[];
  final queries = <List<NostrFilter>>[];
  final stored = <NostrEvent>[];

  /// Holds each publish where the session waits on the relay's rate limit.
  Future<void>? gate;

  /// Completes when a publish reaches the rate limit.
  final atGate = Completer<void>();

  /// Runs once the event is on the wire, before the outcome.
  FutureOr<void> Function(NostrEvent)? onPublish;

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async {
    if (!atGate.isCompleted) atGate.complete();
    await gate;
    if (mayPublish != null && !await mayPublish()) {
      throw StateError('Event no longer wanted');
    }
    published.add(event);
    await onPublish?.call(event);
    final outcome = outcomes.isEmpty ? null : outcomes.removeAt(0);
    if (outcome != null) throw outcome;
    // Like the relay, a republished event is a duplicate of the stored one.
    if (!stored.any((copy) => copy.id == event.id)) stored.add(event);
    return event;
  }

  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    queries.add(filters);
    // Like the relay, a deleted event no longer reads.
    return [
      for (final filter in filters)
        ...stored.where((event) => filter.ids!.contains(event.id)),
    ];
  }
}

void main() {
  late Directory directory;
  late TextOutboxStore store;

  setUp(() async {
    directory = await Directory.systemTemp.createTemp('text-outbox-test');
    store = TextOutboxStore(directory: () async => directory);
  });

  tearDown(() async {
    store.close();
    await directory.delete(recursive: true);
  });

  void reopen() {
    store.close();
    store = TextOutboxStore(directory: () async => directory);
  }

  TextOutboxDelivery delivery(
    _Relay relay, {
    List<NostrEvent>? accepted,
    List<ChannelMember> members = const [],
    Future<void> Function(TextOutboxMessage)? prepare,
  }) => TextOutboxDelivery(
    store: store,
    releaseDraft: (_) async => true,
    sender: SendMessage(
      signedEventRelay: SignedEventRelay(session: relay, nsec: _keys.nsec),
      fetchMembers: (_) async => members,
      readUserCache: () => const {},
      addLocalMessage: (_, _) {},
      completeLocalMessage: (_, _) {},
      removeLocalMessage: (_, _) {},
    ),
    prepare: prepare,
    showAccepted: (_, event) => accepted?.add(event!),
  );

  test('offline text survives restart, waits for the orphan sweep, and signs '
      'in compose order', () async {
    await store.enqueue(_scope, 'one', _draft('first'));
    await store.enqueue(_scope, 'one', _draft('duplicate tap'));
    await store.enqueue(_scope, 'two', _draft('second'));
    await store.enqueue(_otherSigner, 'orphan', _draft('removed signer'));
    await store.enqueue(_scope, 'three', _draft('third'));
    await store.enqueue(_scope, 'again', _draft('third'));
    reopen();
    final beforeConnect = await store.list(_scope);
    expect(beforeConnect.map((row) => row.id), [
      'one',
      'two',
      'three',
      'again',
    ]);
    expect(beforeConnect.every((row) => row.signedEvent == null), isTrue);
    expect(beforeConnect.first.draft.text, 'first');

    // Startup's sweep is still running when the relay connects.
    final sweep = Completer<void>();
    store.reconciled = sweep.future.then((_) => store.removeOrphans({_scope}));
    final relay = _Relay();
    relay.onPublish = (event) async {
      // The exact bytes are saved before they reach the wire.
      final saved = (await store.list(_scope)).first.signedEvent;
      expect(saved?.toJson(), event.toJson());
    };
    final accepted = <NostrEvent>[];
    final drained = delivery(
      relay,
      accepted: accepted,
    ).drain(_scope, () => true);
    await Future<void>.delayed(const Duration(milliseconds: 100));
    expect(relay.published, isEmpty);
    sweep.complete();

    expect(await drained, isFalse);
    expect(relay.published.map((event) => event.content), [
      'first',
      'second',
      'third',
      'third',
    ]);
    expect(relay.published.first.tags, [
      ['h', 'channel'],
      ['e', 'root', '', 'root'],
      ['e', 'parent', '', 'reply'],
      ['mention', _reference],
      ['client-id', 'one'],
    ]);
    // The same text sent twice stays two messages, even signed in one second.
    expect(relay.published.last.tags.last, ['client-id', 'again']);
    expect(relay.stored.map((event) => event.id).toSet(), hasLength(4));
    expect(accepted.map((event) => event.id), [
      for (final event in relay.published) event.id,
    ]);
    expect(relay.queries, isEmpty);
    expect(await store.list(_scope), isEmpty);
    expect(await store.list(_otherSigner), isEmpty);
  });

  test('an unanswered send republishes its saved event without a lookup '
      'across restarts', () async {
    await store.enqueue(_scope, 'send', _draft('recoverable message'));
    final relay = _Relay([
      RelayAckLostError(),
      RelayAckTimeoutError('no answer'),
      RelayNotConnectedError(),
    ]);
    final accepted = <NostrEvent>[];

    for (var attempt = 0; attempt < 3; attempt++) {
      expect(await delivery(relay).drain(_scope, () => true), isTrue);
      final row = (await store.list(_scope)).single;
      expect(row.status, TextOutboxStatus.pending);
      expect(row.signedEvent?.toJson(), relay.published.first.toJson());
      reopen();
    }
    expect(
      await delivery(relay, accepted: accepted).drain(_scope, () => true),
      isFalse,
    );

    final first = relay.published.first.toJson();
    expect(relay.published.map((event) => event.toJson()), [
      first,
      first,
      first,
      first,
    ]);
    expect(relay.queries, isEmpty);
    expect(accepted.single.toJson(), first);
    expect(await store.list(_scope), isEmpty);
  });

  for (final relayHas in ['exact', 'forged copy', 'nothing']) {
    test('an expiry refusal asks a strong read: relay has $relayHas', () async {
      // Signed before a long outage.
      final draft = _draft('keep my message');
      await store.enqueue(
        _scope,
        'send',
        draft,
        possiblySent: _sign(draft, age: const Duration(hours: 1)),
      );
      final relay = _Relay([
        RelayAckLostError(),
        RelayEventRejectedException(_expired),
      ]);
      final accepted = <NostrEvent>[];

      expect(await delivery(relay).drain(_scope, () => true), isTrue);
      final first = relay.published.single;
      if (relayHas == 'exact') relay.stored.add(first);
      if (relayHas == 'forged copy') {
        relay.stored.add(
          NostrEvent(
            id: first.id,
            pubkey: first.pubkey,
            createdAt: first.createdAt,
            kind: first.kind,
            tags: first.tags,
            content: first.content,
            sig: '0' * 128,
          ),
        );
      }
      reopen();
      expect(
        await delivery(relay, accepted: accepted).drain(_scope, () => true),
        isFalse,
      );

      // Only the writer's copy decides: a replica may not have caught up.
      expect(relay.queries.single.map((filter) => filter.toJson()), [
        {
          'kinds': [EventKind.streamMessage],
          'limit': 1,
          'ids': [first.id],
          '#h': ['channel'],
          'since': first.createdAt,
          'until': first.createdAt,
          'consistency': 'strong',
        },
      ]);
      expect(relay.published.map((event) => event.id), [first.id, first.id]);
      if (relayHas == 'exact') {
        expect(accepted.single.id, first.id);
        expect(await store.list(_scope), isEmpty);
        return;
      }
      // A miss can't tell an undelivered send from a deleted one, so the
      // text waits for the user rather than being signed again.
      final unconfirmed = (await store.list(_scope)).single;
      expect(unconfirmed.status, TextOutboxStatus.unconfirmed);
      expect(unconfirmed.signedEvent, isNull);
      expect(unconfirmed.draft.text, 'keep my message');
      expect(
        await delivery(relay, accepted: accepted).drain(_scope, () => true),
        isFalse,
      );
      expect(relay.published, hasLength(2));

      // One Send again signs and delivers it.
      await store.retry(_scope, unconfirmed.id);
      expect(
        await delivery(relay, accepted: accepted).drain(_scope, () => true),
        isFalse,
      );
      expect(relay.published, hasLength(3));
      expect(relay.published.last.id, isNot(first.id));
      expect(accepted.single.id, relay.published.last.id);
      expect(await store.list(_scope), isEmpty);
    });
  }

  for (final (refusal, transient) in [
    ('blocked: archived', false),
    ('rate-limited: slow down', true),
  ]) {
    test('a refusal keeps the saved event: $refusal', () async {
      await store.enqueue(_scope, 'send', _draft('refused once'));
      final relay = _Relay([RelayEventRejectedException(refusal)]);
      final accepted = <NostrEvent>[];

      expect(await delivery(relay).drain(_scope, () => true), transient);
      final row = (await store.list(_scope)).single;
      expect(
        row.status,
        transient ? TextOutboxStatus.pending : TextOutboxStatus.failed,
      );
      expect(row.signedEvent?.toJson(), relay.published.single.toJson());
      if (!transient) await store.retry(_scope, row.id);

      expect(
        await delivery(relay, accepted: accepted).drain(_scope, () => true),
        isFalse,
      );
      expect(relay.published.map((event) => event.id).toSet(), {
        accepted.single.id,
      });
      expect(relay.queries, isEmpty);
      expect(await store.list(_scope), isEmpty);
    });
  }

  for (final cause in ['content changed', 'recipient left']) {
    for (final relayHas in ['stored', 'nothing']) {
      test('a saved send that no longer validates is looked up first: '
          '$cause, relay has $relayHas', () async {
        final draft = _draft(
          'hello',
          recipients: [if (cause == 'recipient left') 'c' * 64],
        );
        final saved = _sign(
          draft,
          content: cause == 'content changed' ? 'what was signed' : null,
        );
        await store.enqueue(_scope, 'saved', draft, possiblySent: saved);
        await store.enqueue(_scope, 'next', _draft('next in line'));
        final relay = _Relay();
        if (relayHas == 'stored') relay.stored.add(saved);
        final accepted = <NostrEvent>[];

        expect(
          await delivery(relay, accepted: accepted).drain(_scope, () => true),
          isFalse,
        );

        expect(relay.queries.single.single.ids, [saved.id]);
        // The saved event is never published again in its changed form, and
        // it never blocks the rows behind it.
        expect(relay.published.map((event) => event.content), ['next in line']);
        expect(accepted.map((event) => event.id), [
          if (relayHas == 'stored') saved.id,
          relay.published.single.id,
        ]);
        final remaining = await store.list(_scope);
        if (relayHas == 'stored') {
          expect(remaining, isEmpty);
        } else {
          // It may have been delivered and then deleted.
          expect(remaining.single.id, 'saved');
          expect(remaining.single.status, TextOutboxStatus.unconfirmed);
          expect(remaining.single.signedEvent, isNull);
        }
      });
    }
  }

  test('sign-out confirmed while a send waits on the rate limit stops it at '
      'the socket', () async {
    await store.enqueue(_scope, 'send', _draft('held at the gate'));
    final relay = _Relay();
    final gate = Completer<void>();
    relay.gate = gate.future;

    final drained = delivery(relay).drain(_scope, () => true);
    await relay.atGate.future;
    store.beginRemoval(_scope.communityId);
    gate.complete();

    expect(await drained, isTrue);
    expect(relay.published, isEmpty);
    expect((await store.list(_scope)).single.signedEvent, isNotNull);
    store.endRemoval(_scope.communityId);
  });

  test('a failed check before signing keeps unsigned text pending', () async {
    await store.enqueue(_scope, 'one', _draft('ownership was settled'));
    var available = false;
    final relay = _Relay();
    Future<void> prepare(TextOutboxMessage _) async {
      if (!available) throw RelayNotConnectedError();
    }

    expect(
      await delivery(relay, prepare: prepare).drain(_scope, () => true),
      isTrue,
    );
    final row = (await store.list(_scope)).single;
    expect(row.status, TextOutboxStatus.pending);
    expect(row.signedEvent, isNull);
    expect(relay.published, isEmpty);
    available = true;
    expect(
      await delivery(relay, prepare: prepare).drain(_scope, () => true),
      isFalse,
    );
    expect(await store.list(_scope), isEmpty);
  });

  test('delivery leaves timelines alone until the relay accepts', () async {
    await store.enqueue(_scope, 'open', _draft('to the open conversation'));
    await store.enqueue(
      _scope,
      'left',
      _draft('to a conversation the user left', channelId: 'left'),
    );
    await store.enqueue(
      _scope,
      'closed',
      _draft('to a closed conversation', channelId: 'closed'),
    );
    final relay = _Relay([RelayAckLostError(), RelayAckLostError()]);
    final open = _RecordingMessages('channel');
    final left = _RecordingMessages('left');
    final container = ProviderContainer(
      overrides: [
        relaySessionProvider.overrideWith(() => relay),
        relayConfigProvider.overrideWith(_Config.new),
        channelMessagesProvider('channel').overrideWith(() => open),
        channelMessagesProvider('left').overrideWith(() => left),
      ],
    );
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider('channel'), (_, _) {});
    container
        .read(relaySessionProvider.notifier)
        .registerVisibleChannel('channel');
    // Opened earlier this session: still cached, nobody shows it.
    container.read(channelMessagesProvider('left'));
    expect(container.exists(channelMessagesProvider('left')), isTrue);
    final runner = TextOutboxDelivery(
      store: store,
      releaseDraft: (_) async => true,
      sender: container.read(outboxSendMessageProvider),
      showAccepted: (message, event) =>
          container.read(showOutboxAcceptedProvider)(
            channelId: message.draft.channelId,
            personal: message.draft.personal,
            event: event!,
          ),
    );

    // Each backoff retry leaves the Pending row as the only trace.
    expect(await runner.drain(_scope, () => true), isTrue);
    expect(await runner.drain(_scope, () => true), isTrue);
    expect(open.calls, isEmpty);
    expect(await runner.drain(_scope, () => true), isFalse);

    final delivered = relay.published.first.id;
    expect(open.calls, ['add $delivered', 'complete $delivered']);
    // Reading a cached chat would rebuild it and subscribe again; its live
    // subscription shows the send once the chat is open.
    expect(left.calls, isEmpty);
    expect(container.exists(channelMessagesProvider('closed')), isFalse);
    for (final channel in ['channel', 'left', 'closed']) {
      expect(
        container.exists(localMessageSendAnimationProvider(channel)),
        isFalse,
      );
    }
    expect(relay.published, hasLength(5));
    expect(await store.list(_scope), isEmpty);
  });

  test(
    'removal fences writes and startup drops orphaned signing scopes',
    () async {
      await store.enqueue(_scope, 'first', _draft('will be removed'));
      await store.enqueue(_otherSigner, 'wrong-signer', _draft('orphan'));
      await store.enqueue(_otherCommunity, 'other', _draft('keep'));
      await store.removeOrphans({_scope, _otherCommunity});
      expect(await store.list(_otherSigner), isEmpty);

      expect(await store.hasMessages(communityId: _scope.communityId), isTrue);
      store.beginRemoval(_scope.communityId);
      store.beginRemoval(_scope.communityId);
      store.endRemoval(_scope.communityId);
      expect(store.isRetiring(_scope.communityId), isTrue);
      await expectLater(
        store.enqueue(_scope, 'late', _draft('late')),
        throwsStateError,
      );
      await store.removeCommunity(_scope.communityId);
      store.endRemoval(_scope.communityId);
      expect(await store.list(_scope), isEmpty);
      expect((await store.list(_otherCommunity)).single.draft.text, 'keep');
    },
  );

  for (final version in [1, 2]) {
    test('version $version rows keep their saved bytes as pending and '
        'republish them unchanged', () async {
      await store.enqueue(_scope, 'one', _draft('saved before upgrading'));
      // Earlier builds signed the row id and milliseconds after the tags.
      final original = _sign(
        _draft('saved before upgrading'),
        identity: [
          ['client-id', 'one'],
          ['ms', '417'],
        ],
      );
      await store.saveSignature(_scope, 'one', original);
      final path = p.join(directory.path, 'outbox.sqlite');
      final database = sqlite3.open(path);
      database.execute(
        'ALTER TABLE outbox ADD COLUMN may_have_sent INTEGER NOT NULL '
        'DEFAULT 0',
      );
      database.execute(
        "UPDATE outbox SET status = 'unconfirmed', may_have_sent = 2",
      );
      database.userVersion = version;
      final signedBytes = database
          .select('SELECT signed_event FROM outbox')
          .single['signed_event'];
      database.close();

      final upgraded = (await store.list(_scope)).single;
      expect(upgraded.status, TextOutboxStatus.pending);
      expect(upgraded.signedEvent?.toJson(), original.toJson());
      final reopened = sqlite3.open(path);
      expect(reopened.userVersion, 3);
      expect(
        reopened
            .select('SELECT signed_event FROM outbox')
            .single['signed_event'],
        signedBytes,
      );
      reopened.close();

      final relay = _Relay();
      final accepted = <NostrEvent>[];
      expect(
        await delivery(relay, accepted: accepted).drain(_scope, () => true),
        isFalse,
      );
      expect(relay.published.single.toJson(), original.toJson());
      expect(relay.queries, isEmpty);
      expect(accepted.single.id, original.id);
      expect(await store.list(_scope), isEmpty);
    });
  }

  test('a newer schema retains the database and its original text', () async {
    await store.enqueue(_scope, 'first', _draft('keep this'));
    final database = sqlite3.open(p.join(directory.path, 'outbox.sqlite'));
    database.userVersion = 4;
    database.close();
    await expectLater(store.list(_scope), throwsStateError);

    final reopened = sqlite3.open(p.join(directory.path, 'outbox.sqlite'));
    expect(reopened.userVersion, 4);
    expect(
      reopened.select('SELECT text FROM outbox').single['text'],
      'keep this',
    );
    reopened.close();
  });
}

class _Config extends RelayConfigNotifier {
  @override
  RelayConfig build() =>
      RelayConfig(baseUrl: 'https://relay.example', nsec: _keys.nsec);
}

/// An open conversation's timeline, recording what delivery shows in it.
class _RecordingMessages extends ChannelMessagesNotifier {
  _RecordingMessages(super.channelId);

  final calls = <String>[];

  @override
  AsyncValue<List<NostrEvent>> build() => const AsyncData([]);

  @override
  void addLocalMessage(NostrEvent event) => calls.add('add ${event.id}');

  @override
  void completeLocalMessage(String eventId) => calls.add('complete $eventId');

  @override
  void removeLocalMessage(String eventId) => calls.add('remove $eventId');
}
