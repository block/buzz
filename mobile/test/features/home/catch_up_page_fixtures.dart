part of 'catch_up_page_test.dart';

class _ReactionRelay extends RelaySessionNotifier {
  void setStatus(SessionStatus status) => state = SessionState(status: status);
  final parentEvents = <NostrEvent>[];
  final parents = <NostrFilter>[];
  final queries = <List<NostrFilter>>[];
  final observers = <void Function(NostrEvent)>[];
  void Function() observe(void Function(NostrEvent) listener) {
    observers.add(listener);
    return () => observers.remove(listener);
  }

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    queries.add(filters);
    return const [];
  }

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    parents.add(filter);
    return parentEvents;
  }

  void deliver(String channel, NostrEvent event) {
    for (final observer in observers) {
      observer(event);
    }
  }
}

class _Reactions extends Fake implements ChannelActions {
  String? target;
  @override
  Future<void> addReaction(
    String eventId,
    String emoji, {
    required String targetAuthor,
  }) async {
    target = eventId;
  }
}

class _Channels extends ChannelsNotifier {
  @override
  bool hasCompleteUnreadWindow(String id) => completeWindow;
  _Channels({
    this.extraChannel = false,
    this.includeDm = false,
    this.groupDm = false,
    this.completeWindow = true,
  });
  final bool includeDm, groupDm, completeWindow;
  final bool extraChannel;
  ObservedUnreadEvent? incoming;
  void deliver(ObservedUnreadEvent event) {
    incoming = event;
    state = AsyncData([...state.requireValue]);
  }

  List<String> get names => [
    'mobile',
    'Walkthrough prep',
    if (extraChannel) 'design',
    if (includeDm) 'DM',
  ];

  @override
  Future<List<Channel>> build() async => [
    for (final name in names)
      Channel(
        id: name,
        name: name,
        channelType: name == 'DM' ? 'dm' : 'stream',
        participantPubkeys: name == 'DM'
            ? [root, author, if (groupDm) 'other']
            : [],
        visibility: 'private',
        description: '',
        createdBy: author,
        createdAt: DateTime(2026),
        memberCount: 2,
        isMember: true,
        labels: name == 'Walkthrough prep' ? ['buzz.solo'] : [],
      ),
  ];

  ObservedUnreadEvent _addressed(String id) {
    final event = NostrEvent(
      id: id,
      pubkey: author,
      createdAt: 99,
      kind: 9,
      tags: [
        ['h', 'mobile'],
        ['e', root, '', 'reply'],
      ],
      content: id,
      sig: '',
    );
    return ObservedUnreadEvent(
      id: id,
      createdAt: event.createdAt,
      rootId: root,
      highPriority: true,
      countsTowardBadge: true,
      activityEvent: event,
      recapEvent: event,
    );
  }

  @override
  Map<String, Map<String, ObservedUnreadEvent>>
  get observedUnreadEventsByChannel => {
    for (final name in names)
      name: {
        if (name == 'mobile')
          for (final id in ['mention', 'reply']) id: _addressed(id),
        if (name == 'Walkthrough prep' && incoming != null)
          incoming!.id: incoming!,
        if (name == 'design' || name == 'Walkthrough prep' || name == 'DM')
          'earlier': ObservedUnreadEvent(
            id: 'earlier',
            createdAt: 90,
            rootId: null,
            highPriority: false,
            countsTowardBadge: false,
            channelCatchUp: name != 'DM',
            recapEvent: NostrEvent(
              id: 'earlier',
              pubkey: name == 'DM' && !groupDm ? author : 'other',
              createdAt: 90,
              kind: 9,
              tags: [
                ['h', name],
              ],
              content: 'Earlier $name message',
              sig: '',
            ),
          ),
        name: ObservedUnreadEvent(
          id: name,
          createdAt: 100,
          rootId: null,
          highPriority: false,
          countsTowardBadge: false,
          channelCatchUp: name != 'DM',
          recapEvent: NostrEvent(
            id: name,
            pubkey: author,
            createdAt: 100,
            kind: 9,
            tags: [
              ['h', name],
              if (name == 'design') ['p', author],
            ],
            content: 'Update in $name',
            sig: '',
          ),
        ),
      },
  };
}

class _Reads extends ReadStateNotifier {
  @override
  ReadStateState build() => const ReadStateState(
    isReady: true,
    pubkey: 'reader',
    contexts: {},
    version: 0,
  );

  @override
  void markContextRead(
    String contextId,
    int unixTimestamp, {
    bool clearForcedMessages = false,
    bool explicit = false,
  }) {
    state = state.copyWithContext(contextId, unixTimestamp);
  }
}

class _LoadedTimeline extends ChannelMessagesNotifier {
  _LoadedTimeline(super.channelId, this.events);
  final List<NostrEvent> events;
  @override
  AsyncValue<List<NostrEvent>> build() => AsyncData(events);

  /// Delivers history late, as a relay does after the chat opens.
  void deliver(List<NostrEvent> events) => state = AsyncData(events);
}
