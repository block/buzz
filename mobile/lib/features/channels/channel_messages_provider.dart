import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/channels/saved_message_store.dart';
import '../../shared/relay/relay.dart';
import 'channel_event_order.dart';
import 'channel_open_timing.dart';
import 'edit_authority.dart';
import 'pending_local_messages_provider.dart';
import 'saved_channel_page.dart';
import 'channel_window.dart';
import 'thread_replies_provider.dart';
import 'thread_summary_refresh_queue.dart';
import 'thread_reply_ownership.dart';
import 'timeline_message.dart';

part 'channel_messages_provider/thread_summaries.dart';
part 'channel_messages_provider/pagination.dart';
part 'channel_messages_provider/notices.dart';
part 'channel_messages_provider/live_delivery.dart';

/// How long a chat nobody shows keeps its live subscription. A brief cover,
/// such as a profile pushed over the chat, returns without a catch-up fetch.
const _liveDetachDelay = Duration(seconds: 30);

const _channelLiveEventKinds = [
  ...EventKind.channelEventKinds,
  EventKind.channelThreadSummary,
];

/// Provides the message list for a specific channel. Registers a live
/// subscription first, then syncs history via the server-assembled channel
/// window fast path, falling back to the legacy websocket history path when the
/// relay does not return a valid NIP-CW bounds overlay.
class ChannelMessagesNotifier extends Notifier<AsyncValue<List<NostrEvent>>>
    with _SummaryEditAuthority {
  final String channelId;
  final bool flatTimeline;
  void Function()? _unsubscribe;
  bool _reachedOldest = false;
  bool _initInFlight = false;
  bool _hasLoadedHistory = false;
  bool _historyRefreshFailed = false;
  AsyncError<List<NostrEvent>>? _accessDenial;
  Future<bool>? _olderInFlight;
  bool _usingChannelWindow = false;
  ChannelPageCursor? _legacyHistoryCursor;
  bool _initialWindowQueryInFlight = false;
  int _initVersion = 0;
  ChannelWindowStore _store = const ChannelWindowStore.empty();
  ChannelWindowStore get _windowStore => _store;

  final List<_QueuedLiveEvent> _pendingLiveEvents = [];
  bool _liveFlushScheduled = false;
  bool _flushingLiveEvents = false;
  final Set<void Function()> _summaryListeners = {};
  bool _suppressSummaryNotify = false;
  bool _deferredSummaryNotify = false;

  void _updateWindowStore(
    ChannelWindowStore Function(ChannelWindowStore store) update,
  ) {
    _drainPendingLiveEvents();
    _store = update(_store);
  }

  void _resetWindowStore() {
    _clearPendingLiveEvents();
    _store = const ChannelWindowStore.empty();
  }

  /// System notices read apart from the window pages (see `_fillNotices`).
  final Map<String, NostrEvent> _notices = {};

  /// Reactions to [_notices] and deletions of those reactions.
  final Map<String, NostrEvent> _noticeAux = {};

  /// Where the next older notice read starts: null before the first read.
  ChannelPageCursor? _noticeCursor;
  bool _noticesReachedStart = false;

  /// The init a notice read is running for, so only one runs per window.
  int? _noticeFillVersion;

  /// Whether a page loaded while a notice read ran, so the read runs again.
  bool _noticeFillAgain = false;
  final Set<String> _liveSummaryRootsDuringInitialWindowQuery = {};
  final Map<String, NostrEvent> _deepLinkEvents = {};
  final Map<String, int> _deepLinkHolds = {}; // Pages holding each target.
  final Map<String, Future<void>> _deepLinkReads = {}; // One read per target.
  Iterable<String> get _retainedDeepLinkEventIds => _deepLinkHolds.keys;
  final Map<String, String> _localReplyRoots = {};
  final Map<String, ChannelWindowThreadSummary> _queryThreadSummaries = {};
  final Map<String, ChannelWindowThreadSummary> _overflowFloors = {};

  /// Thread summaries from the window a reconnect discarded. They stand,
  /// below every fresher source, until the replacement history lands, so
  /// reply counts don't blink off during the catch-up.
  Map<String, ChannelWindowThreadSummary> _reconnectSummaries = const {};
  final Map<String, int> _threadQueryVersions = {};
  final Map<String, int> _threadEvidenceVersions = {};
  int _threadQuerySerial = 0;
  final _deletionSummaryUncertainty = <String, _DeletionSummaryUncertainty>{};
  final _replyOwnership = ThreadReplyOwnership();
  final _processedDeletionTargets = <String>{};
  final _deferredDeletionTargets =
      <String, ({Set<String> candidates, int version})>{};
  late final _deletionOwnerQueue = _DeletionOwnerQueue(
    onCapacity: _drainDeferredDeletionOwners,
    canRun: () =>
        ref.mounted &&
        _hasListeners &&
        ref.read(relaySessionProvider).status == SessionStatus.connected,
  );
  bool _hasListeners = true;
  ChannelOpenTimer? _openTimer;
  // The first load's untimed refusal, for a refusal that comes via a thread.
  ChannelOpenTimer? _openRefusal;
  Timer? _liveDetachTimer;
  bool _liveDetached = false;
  late final _summaryRefreshes = ThreadSummaryRefreshQueue(
    refresh: _refreshOverflowSummary,
    canRun: () =>
        ref.mounted &&
        _hasListeners &&
        ref.read(relaySessionProvider).status == SessionStatus.connected,
    onSettled: _notifySummaryListeners,
  );

  ChannelMessagesNotifier(this.channelId, {this.flatTimeline = false});

  bool get _summaryMounted => ref.mounted;
  RelaySessionNotifier get _summarySession =>
      ref.read(relaySessionProvider.notifier);

  void _pruneSavedTargets(
    SavedMessageScope scope,
    Set<String> targets, {
    required bool edited,
  }) =>
      pruneSavedMessageTargets(ref, scope, channelId, targets, edited: edited);

  void _foldLiveThreadReplies(String root, List<NostrEvent> replies) {
    final args = ThreadRepliesArgs(channelId: channelId, rootId: root);
    final liveReplies = threadLiveRepliesProvider(args);
    if (!ref.exists(liveReplies)) return;
    final relayReplies = threadRepliesProvider(args);
    if (ref.exists(relayReplies)) {
      final current = ref.read(relayReplies);
      if (current.hasError && !current.hasValue) {
        if (!isRelayChannelAccessDenied(current.error!)) {
          ref.invalidate(relayReplies);
        }
        return;
      }
    }
    ref.read(liveReplies.notifier).fold(replies);
  }

  void _confirmLocalThreadReplies(String root, Set<String> ids) {
    final localReplies = threadLocalRepliesProvider(
      ThreadRepliesArgs(channelId: channelId, rootId: root),
    );
    if (ref.exists(localReplies)) {
      ref.read(localReplies.notifier).confirm(ids);
    }
  }

  /// Last successfully loaded messages, preserved across reconnections so the
  /// UI can show stale data instead of a blank loading spinner.
  List<NostrEvent>? _lastKnownMessages;

  /// Whether any live or historical messages have been loaded.
  ///
  /// This distinguishes a genuinely loaded empty channel from the synthetic
  /// empty value returned while the relay is not yet connected.
  bool get hasLoadedMessages => _lastKnownMessages != null;

  /// A complete history response can replace the saved preview.
  bool get hasLoadedHistory => _hasLoadedHistory;

  bool get historyRefreshFailed => _historyRefreshFailed;

  void retryHistoryRefresh() {
    _historyRefreshFailed = false;
    ref.notifyListeners();
    ref.invalidateSelf();
  }

  /// Whether a loaded timeline is resubscribing and fetching its newest
  /// history, as after a reconnect, to become current again.
  bool get isCatchingUp => _initInFlight && hasLoadedMessages;

  /// Whether a read of the newest window is running or still to come, as
  /// while offline, before a detached chat rebuilds or behind Retry.
  bool get windowRefreshDue =>
      _initInFlight ||
      state.hasError ||
      _liveDetached ||
      ref.read(relaySessionProvider).status != SessionStatus.connected;

  Map<String, ChannelWindowThreadSummary> get threadSummaries => {
    for (final entry in _baseThreadSummaries.entries)
      entry.key: _deletionSummaryUncertainty.containsKey(entry.key)
          ? ChannelWindowThreadSummary(
              replyCount: entry.value.replyCount,
              descendantCount: entry.value.descendantCount,
              lastReplyAt: entry.value.lastReplyAt,
              participantPubkeys: entry.value.participantPubkeys,
              isLowerBound: true,
              isCountPending: true,
            )
          : entry.value,
  };

  /// Registers a callback invoked when [threadSummaries] changes without
  /// necessarily republishing the message list. Returns a removal callback.
  void Function() addSummaryListener(void Function() listener) {
    _summaryListeners.add(listener);
    return () => _summaryListeners.remove(listener);
  }

  void _notifySummaryListeners() {
    if (_suppressSummaryNotify) {
      _deferredSummaryNotify = true;
      return;
    }
    for (final listener in List<void Function()>.of(_summaryListeners)) {
      listener();
    }
  }

  void _publishSummaryChange() {
    _notifySummaryListeners();
  }

  Map<String, ChannelWindowThreadSummary> get _baseThreadSummaries => {
    ..._reconnectSummaries,
    ...channelWindowThreadSummaries(_windowStore),
    ..._queryThreadSummaries,
    ..._overflowFloors,
  };

  @override
  AsyncValue<List<NostrEvent>> build() {
    final sessionState = ref.watch(relaySessionProvider);
    // Riverpod defers rebuilding a provider nobody is listening to until it
    // is listened to or read again, and then skips onResume. So a build
    // always means the chat is wanted.
    _hasListeners = true;
    _liveDetached = false;
    ref.onCancel(() {
      _hasListeners = false;
      _openTimer = null;
      _openRefusal = null;
      _deletionOwnerQueue.pause();
      _summaryRefreshes.pause();
      _liveDetachTimer?.cancel();
      _liveDetachTimer = Timer(_liveDetachDelay, _detachLive);
    });
    ref.onResume(() {
      _hasListeners = true;
      _liveDetachTimer?.cancel();
      _liveDetachTimer = null;
      if (_liveDetached) {
        // Keep the cached timeline on screen while a rebuild resubscribes
        // and catches up, as after a reconnect. Callbacks can't use ref, so
        // rebuild just after; until then the window is still due a refresh.
        Future.microtask(() {
          if (ref.mounted) ref.invalidateSelf();
        });
      }
      Future.microtask(_summaryRefreshes.resume);
      Future.microtask(_deletionOwnerQueue.resume);
    });
    ref.onDispose(() {
      _initVersion++;
      _liveDetachTimer?.cancel();
      _liveDetachTimer = null;
      _deletionOwnerQueue.pause();
      _summaryRefreshes.pause();
      _clearPendingLiveEvents();
      _clearSubscription();
    });

    if (sessionState.status != SessionStatus.connected) {
      _initVersion++;
      _initInFlight = false;
      _initialWindowQueryInFlight = false;
      _liveSummaryRootsDuringInitialWindowQuery.clear();
      _clearPendingLiveEvents();
      return _accessDenial ?? AsyncData(_lastKnownMessages ?? const []);
    }

    _reachedOldest = false;
    if (_windowStore.pages.isNotEmpty) {
      _reconnectSummaries = channelWindowThreadSummaries(_windowStore);
    }
    _resetWindowStore();
    _notices.clear();
    _noticeAux.clear();
    _noticeCursor = null;
    _noticesReachedStart = false;
    _noticeFillAgain = false;
    // A reconnect window can lag a confirmed thread query and contains only
    // top-level rows. Keep known replies as summary evidence, including their
    // deletion markers so a reset cannot resurrect a deleted reply.
    for (final event in _lastKnownMessages ?? const <NostrEvent>[]) {
      if (event.threadReference.parentId != null ||
          event.kind == EventKind.deletion ||
          event.kind == EventKind.nip29DeleteEvent) {
        _mergeWindowEventIntoStore(event);
      }
    }
    _usingChannelWindow = false;
    _initialWindowQueryInFlight = false;
    _liveSummaryRootsDuringInitialWindowQuery.clear();
    _init();
    if (_accessDenial case final denial?) return denial;
    if (_lastKnownMessages case final cached? when cached.isNotEmpty) {
      return AsyncData(cached);
    }
    return const AsyncLoading();
  }

  Future<void> _init() async {
    final initVersion = ++_initVersion;
    _initInFlight = true;
    _historyRefreshFailed = false;
    _clearSubscription();
    final cacheScope = ref.read(savedMessageScopeProvider);
    final cache = ref.read(savedMessageStoreProvider);
    final ticket = cacheScope == null
        ? null
        : cache.capture(cacheScope, (channelId: channelId, rootId: ''));
    ChannelOpenTimer? openTimer;
    final refusal = ChannelOpenTimer.refusal(ref, loaded: _hasLoadedHistory);
    _openRefusal = refusal;
    try {
      final session = ref.read(relaySessionProvider.notifier);

      try {
        final unsubscribe = await session.subscribe(
          NostrFilter(
            kinds: _channelLiveEventKinds,
            tags: {
              '#h': [channelId],
            },
            since: _currentUnixSeconds(),
            limit: 200,
          ),
          (event) {
            if (!_isCurrentInit(initVersion) || _accessDenial != null) return;
            _enqueueLiveEvent(initVersion, event, cacheScope);
          },
          onClosed: (message) {
            if (!_isCurrentInit(initVersion) ||
                !isRelayChannelAccessDenied(message)) {
              return;
            }
            if (isRelayChannelSubscriptionRevoked(message)) {
              // Auto-archive also closes live delivery. Retire this read and
              // let a fresh history request establish whether access remains.
              _detachLive();
              ref.invalidateSelf();
              return;
            }
            _denyAccess(
              Exception(message),
              StackTrace.current,
              cache,
              cacheScope,
              openTimer ?? _openTimer?.running ?? refusal,
            );
          },
        );
        if (!_isCurrentInit(initVersion)) {
          unsubscribe();
          return;
        }
        _unsubscribe = unsubscribe;
      } catch (error) {
        if (!_isCurrentInit(initVersion)) return;
        debugPrint(
          '[ChannelMessagesNotifier] live subscription failed for $channelId: $error',
        );
      }

      openTimer = _hasLoadedHistory
          ? null
          : ChannelOpenTimer.resume(_openTimer, ref);
      // Shared only while the chat is open: a return later is a new open.
      if (_hasListeners) _openTimer = openTimer;
      final historyVersion = ++_threadQuerySerial;
      final (history, wireEvents) = await _fetchNewestHistory(
        session,
        initVersion,
      );
      if (!_isCurrentInit(initVersion)) return;
      // Legacy history can return an empty result for a refused read.
      if (_accessDenial != null && !_usingChannelWindow && history.isEmpty) {
        return;
      }
      if (!_usingChannelWindow) {
        _legacyHistoryCursor = history.isEmpty
            ? null
            : _nextCursor(history, null, 'Channel history');
      }
      _confirmLocalMessages(history.map((event) => event.id));

      final existing = state.value ?? const <NostrEvent>[];
      final existingIds = existing.map((event) => event.id).toSet();
      final merged = _withDeepLinkEvents([
        ...existing,
        ...history.where((event) => existingIds.add(event.id)),
      ]);
      _lastKnownMessages = merged;
      _hasLoadedHistory = true;
      _accessDenial = null;
      _reconnectSummaries = const {};
      _reconcileRetainedSummaryPayloads(merged);
      _reconcileRetainedAggregates(historyVersion);
      // Clear before publishing so the rebuild it triggers is no longer
      // catching up.
      _initInFlight = false;
      state = AsyncData(merged);
      _notifySummaryListeners();
      // An open the member left before it finished still took this long.
      openTimer?.finish();
      _openTimer = null;
      _openRefusal = null;
      if (ticket != null && _hasListeners) {
        unawaited(
          saveMessagePage(
            ref,
            cache,
            ticket,
            wireEvents,
            isCurrent: () => _isCurrentInit(initVersion),
          ),
        );
      }
      _summaryRefreshes.resume();
      unawaited(_fillNotices());
    } catch (e, st) {
      if (!_isCurrentInit(initVersion)) return;
      if (isRelayChannelAccessDenied(e)) {
        _denyAccess(e, st, cache, cacheScope, openTimer ?? refusal);
        return;
      }
      openTimer?.finish(error: e);
      _openTimer = null;
      _openRefusal = null;
      if (_accessDenial != null) return;
      _historyRefreshFailed = true;
      final fallbackMessages = state.value ?? _lastKnownMessages;
      if (fallbackMessages != null) {
        debugPrint(
          '[ChannelMessagesNotifier] history sync failed for $channelId: $e',
        );
        _initInFlight = false;
        state = AsyncData(fallbackMessages);
        // The fallback is usually the list already on screen, which Riverpod
        // treats as unchanged. Notify anyway so the page sees catch-up end.
        ref.notifyListeners();
        return;
      }
      _initInFlight = false;
      state = AsyncError(e, st);
    } finally {
      if (_isCurrentInit(initVersion)) {
        _initInFlight = false;
        _deletionOwnerQueue.resume();
      }
    }
  }

  bool get isAccessDenied => _accessDenial != null;

  void denyAccessFromThread(Object error, StackTrace stackTrace) => _denyAccess(
    error,
    stackTrace,
    ref.read(savedMessageStoreProvider),
    ref.read(savedMessageScopeProvider),
    _openTimer?.running ?? _openRefusal,
  );

  void _denyAccess(
    Object error,
    StackTrace stackTrace,
    SavedMessageStore cache,
    SavedMessageScope? scope, [
    ChannelOpenTimer? openTimer,
  ]) {
    _detachLive();
    _openTimer = null;
    _openRefusal = null;
    openTimer?.finish(error: error);
    _lastKnownMessages = null;
    _hasLoadedHistory = false;
    _resetWindowStore();
    _usingChannelWindow = false;
    _legacyHistoryCursor = null;
    _reconnectSummaries = const {};
    _queryThreadSummaries.clear();
    _overflowFloors.clear();
    _deepLinkEvents.clear();
    _notices.clear();
    _noticeAux.clear();
    if (scope != null) {
      unawaited(cache.removeChannel(scope, channelId));
      invalidateSavedMessagePreviews(ref, channelId);
    }
    final denial = AsyncError<List<NostrEvent>>(error, stackTrace);
    _accessDenial = denial;
    state = denial;
    _notifySummaryListeners();
  }

  Future<(List<NostrEvent>, List<NostrEvent>)> _fetchNewestHistory(
    RelaySessionNotifier session,
    int initVersion,
  ) async {
    if (flatTimeline) {
      _usingChannelWindow = false;
      final history = await session.fetchHistory(
        NostrFilters.messages(channelId),
      );
      history.sort(compareChannelTimelineEventsChronologically);
      return (history, history.reversed.toList());
    }
    try {
      _initialWindowQueryInFlight = true;
      final pageVersion = ++_threadQuerySerial;
      final wireEvents = await session.queryRelay([_channelWindowFilter(null)]);
      if (!_isCurrentInit(initVersion)) {
        return const (<NostrEvent>[], <NostrEvent>[]);
      }
      final page = parseChannelWindowResponse(wireEvents, channelId, null);
      _initialWindowQueryInFlight = false;
      _updateWindowStore(
        (store) => replaceNewestChannelWindow(
          store,
          page,
          retainLiveSummaryRootIds: _liveSummaryRootsDuringInitialWindowQuery,
        ),
      );
      _reconnectSummaries = const {};
      _liveSummaryRootsDuringInitialWindowQuery.clear();
      _pruneOffWindowReplies();
      _usingChannelWindow = true;
      _reconcilePageSummaries(page, pageVersion);
      _reachedOldest = !channelWindowHasMore(_windowStore);
      return (_windowEvents(), wireEvents);
    } catch (error) {
      if (!_isCurrentInit(initVersion)) rethrow;
      _initialWindowQueryInFlight = false;
      _liveSummaryRootsDuringInitialWindowQuery.clear();
      // Legacy history would re-run the timed-out work another way.
      // An access refusal must reach the outer cache-clearing handler. A
      // second transport cannot turn that refusal into a transient failure.
      if (isRelayDeadlineError(error) || isRelayChannelAccessDenied(error)) {
        rethrow;
      }
      debugPrint(
        '[ChannelMessagesNotifier] channel window unavailable for $channelId, falling back to WS history: $error',
      );
      _usingChannelWindow = false;
      final history = await session.fetchHistory(
        NostrFilters.messages(channelId),
      );
      history.sort(compareChannelTimelineEventsChronologically);
      return (history, history.reversed.toList());
    }
  }

  void _handleLiveEvent(
    NostrEvent event, {
    bool authoritative = true,
    int? summaryVersion,
  }) => _applyLiveEvents(
    [event],
    authoritative: authoritative,
    summaryVersion: summaryVersion,
  );

  bool _mergeWindowEventIntoStore(
    NostrEvent event, {
    int? summaryVersion,
    bool deferTrimAndReconcile = false,
  }) {
    final isTimelineRow = EventKind.channelTimelineContentKinds.contains(
      event.kind,
    );
    final thread = isTimelineRow ? event.threadReference : null;
    if (thread?.parentId != null) {
      // Replies are kept in the store rather than dropped here, matching
      // desktop: the main timeline filters them out at render
      // (`buildMainTimelineEntries`), and their parent's "N replies" row needs
      // them as the local half of the summary merge when the relay's
      // best-effort recount is delayed, lost, or older than this reply.
    }
    // Thread summaries are neither a timeline row nor an aux event, but they are
    // how the root's "N replies" row learns a reply landed — a reply itself
    // never reaches the main timeline. Dropping them here meant the count only
    // appeared after leaving the channel and coming back, which refetched.
    if (!isTimelineRow &&
        event.kind != EventKind.channelThreadSummary &&
        !EventKind.channelAuxEventKinds.contains(event.kind)) {
      return false;
    }

    var changed = false;
    _updateWindowStore((store) {
      final next = mergeLiveChannelWindowEvent(
        store,
        event,
        isTimelineRow: isTimelineRow,
        // Deep-link roots stay visible independently of the newest window.
        // Keep their reply evidence under the same payload bounds as other roots.
        retainOutsideWindow:
            thread?.parentId != null &&
            _retainedDeepLinkEventIds.contains(thread?.rootId),
      );
      if (identical(next, store)) return store;
      changed = true;
      return next;
    });
    if (!changed) return false;
    if (event.kind == EventKind.channelThreadSummary) {
      _applyLiveThreadSummary(event, summaryVersion);
    }
    if (!deferTrimAndReconcile) {
      _trimReplyOverlay();
      if (event.kind == EventKind.channelThreadSummary) {
        _reconcileLiveSummaryPayloads(event);
      }
    }
    return true;
  }

  List<NostrEvent> _boundedReplies(Iterable<NostrEvent> events) {
    final sorted = events.toList()
      ..sort((a, b) => compareThreadRepliesChronologically(b, a));
    final counts = <String?, int>{};
    final seen = <String>{};
    final retained = <NostrEvent>[];
    for (final event in sorted) {
      if (!seen.add(event.id)) continue;
      final root = event.threadReference.rootId;
      final count = counts[root] ?? 0;
      if (count >= _maxCachedRepliesPerRoot) continue;
      retained.add(event);
      counts[root] = count + 1;
      if (retained.length == _maxCachedReplies) break;
    }
    return retained;
  }

  List<NostrEvent> _boundEventReplies(List<NostrEvent> events) {
    if (flatTimeline) return events;
    final replies = events.where(
      (event) =>
          EventKind.channelTimelineContentKinds.contains(event.kind) &&
          event.threadReference.parentId != null,
    );
    final retained = _boundedReplies(replies).map((event) => event.id).toSet();
    _reconcileEvictedReplies(replies, retained);
    return events
        .where(
          (event) =>
              !EventKind.channelTimelineContentKinds.contains(event.kind) ||
              event.threadReference.parentId == null ||
              retained.contains(event.id),
        )
        .toList();
  }

  void _trimReplyOverlay() {
    final replies = _windowStore.liveOverlay
        .where((event) => event.threadReference.parentId != null)
        .toList();
    if (replies.length <= _maxCachedRepliesPerRoot) return;
    final retained = _boundedReplies(replies).map((event) => event.id).toSet();
    if (retained.length == replies.length) return;
    _reconcileEvictedReplies(replies, retained);
    _updateWindowStore(
      (store) => ChannelWindowStore(
        pages: store.pages,
        liveOverlay: store.liveOverlay
            .where(
              (event) =>
                  event.threadReference.parentId == null ||
                  retained.contains(event.id),
            )
            .toList(),
        liveAux: store.liveAux,
        liveThreadSummaries: store.liveThreadSummaries,
      ),
    );
  }

  void _confirmIndexedLocalReplies(Iterable<String> ids) {
    final targets = ids.toSet();
    for (final id in targets) {
      final root = _localReplyRoots.remove(id);
      if (root == null) continue;
      final provider = threadLocalRepliesProvider(
        ThreadRepliesArgs(channelId: channelId, rootId: root),
      );
      if (ref.exists(provider)) ref.read(provider.notifier).confirm({id});
    }
    _confirmLocalMessages(targets);
  }

  void _confirmLocalMessages(Iterable<String> eventIds) {
    ref
        .read(pendingLocalMessagesProvider(channelId).notifier)
        .confirm(eventIds);
  }

  /// Reserves a version for a thread query without treating it as evidence.
  int beginThreadQuery(String rootId) => _reserveThreadQuery(rootId);

  /// Releases a failed or disposed query while preserving newer evidence.
  void failThreadQuery(String rootId, int version) =>
      _retireThreadQuery(rootId, version);

  /// Snapshots unacknowledged replies that still require explicit deletion proof.
  Set<String> unconfirmedThreadReplyIds(String rootId) => {
    for (final entry in _localReplyRoots.entries)
      if (entry.value == rootId) entry.key,
  };

  /// Reserves the next bounded proof batch, rotating pending sends fairly.
  List<String> nextThreadDeletionProofTargets(Set<String> missingIds) =>
      _rotateDeletionProofTargets(missingIds);

  /// Snapshots cached overlay replies covered by a query for this outer root.
  Set<String> cachedThreadReplyIds(String rootId) =>
      _cachedThreadReplyIdsByRoot(only: rootId)[rootId] ?? <String>{};

  /// Snapshots cached overlay replies for every outer root, or only [only].
  Map<String, Set<String>> _cachedThreadReplyIdsByRoot({String? only}) {
    final deletedIds = {
      for (final event in [
        ..._windowStore.liveAux,
        if (!_usingChannelWindow) ...?_lastKnownMessages,
        for (final page in _windowStore.pages) ...page.aux,
      ])
        if (event.kind == EventKind.deletion ||
            event.kind == EventKind.nip29DeleteEvent)
          for (final tag in event.tags)
            if (tag.length > 1 && tag[0] == 'e') tag[1],
    };
    final byRoot = <String, Set<String>>{};
    void add(String root, String id) {
      if ((only == null || root == only) && !deletedIds.contains(id)) {
        (byRoot[root] ??= <String>{}).add(id);
      }
    }

    for (final entry in _localReplyRoots.entries) {
      add(entry.value, entry.key);
    }
    for (final event in _cachedThreadEvents) {
      final thread = event.threadReference;
      if (thread.parentId != null) add(thread.rootId!, event.id);
    }
    return byRoot;
  }

  /// Applies explicit deletion evidence fetched for cached replies.
  /// [scopedTargetIds] are targets of the authenticated channel-scoped query;
  /// a matching target permits kind-5 wire events without an h tag, including
  /// multi-target markers that also name events outside this query.
  /// [reconciledTargetIds] were already excluded by an applied complete scan.
  void cacheThreadDeletions(
    Iterable<NostrEvent> deletions, {
    Set<String> scopedTargetIds = const {},
    Set<String> reconciledTargetIds = const {},
  }) {
    if (_accessDenial != null) return;
    List<NostrEvent>? events;
    for (final event in deletions) {
      final targets = event.tags
          .where((tag) => tag.length > 1 && tag[0] == 'e')
          .map((tag) => tag[1])
          .toSet();
      final scopedStandardDeletion =
          event.kind == EventKind.deletion &&
          event.channelId == null &&
          targets.isNotEmpty &&
          targets.any(scopedTargetIds.contains);
      if ((!scopedStandardDeletion && event.channelId != channelId) ||
          (event.kind != EventKind.deletion &&
              event.kind != EventKind.nip29DeleteEvent)) {
        throw StateError('Expected a deletion in channel $channelId.');
      }
      _mergeWindowEventIntoStore(event);
      events ??= state.value ?? _lastKnownMessages ?? const <NostrEvent>[];
      _replyOwnership.record(events);
      final affectedTargets = scopedStandardDeletion
          ? targets
                .where(
                  (id) =>
                      scopedTargetIds.contains(id) ||
                      _replyOwnership.rootFor(id) != null ||
                      events!.any((cached) => cached.id == id),
                )
                .toSet()
          : targets;
      final reconciled = affectedTargets.intersection(reconciledTargetIds);
      _retireDeferredDeletionTargets(reconciled);
      _rememberDeletionTargets(reconciled);
      final before = events;
      events = _mergeEvent(events, event);
      _refreshDeletedSummaries(affectedTargets, before);
      _confirmIndexedLocalReplies(affectedTargets);
    }
    final updated =
        events ?? state.value ?? _lastKnownMessages ?? const <NostrEvent>[];
    _lastKnownMessages = updated;
    state = AsyncData(updated);
    _notifySummaryListeners();
  }

  void _pruneOffWindowReplies() {
    _rememberDeletionTargets({
      for (final event in [
        ..._windowStore.liveAux,
        for (final page in _windowStore.pages) ...page.aux,
      ])
        if (event.kind == EventKind.deletion ||
            event.kind == EventKind.nip29DeleteEvent)
          for (final tag in event.tags)
            if (tag.length > 1 && tag[0] == 'e') tag[1],
    });
    final roots = {
      for (final page in _windowStore.pages)
        for (final row in page.rows) row.event.id,
      for (final event in _windowStore.liveOverlay)
        if (event.threadReference.parentId == null) event.id,
      ..._retainedDeepLinkEventIds,
    };
    bool keepReply(NostrEvent event) =>
        event.threadReference.parentId == null ||
        roots.contains(event.threadReference.rootId);
    _updateWindowStore((store) {
      final overlay = store.liveOverlay.where(keepReply).toList();
      final retainedIds = {...roots, ...overlay.map((event) => event.id)};
      return ChannelWindowStore(
        pages: store.pages,
        liveOverlay: overlay,
        liveAux: store.liveAux
            .where(
              (event) => event.tags.any(
                (tag) =>
                    tag.length > 1 &&
                    tag[0] == 'e' &&
                    retainedIds.contains(tag[1]),
              ),
            )
            .toList(),
        liveThreadSummaries: store.liveThreadSummaries,
      );
    });
    // Keep the currently displayed snapshot intact until the next window
    // publication drops off-window roots and their reply evidence together.
  }

  /// Publishes an insertion-complete thread scan, preserving aggregate facts
  /// before payload eviction. Only absent pre-query, accepted IDs are removed;
  /// in-flight sends and arrivals after the query began remain provisional.
  /// Returns whether this scan applied, rather than losing to newer evidence.
  bool cacheCompleteThreadQuery(
    String rootId,
    Set<String> queriedIds,
    List<NostrEvent> replies, {
    Set<String> provisionalReplyIds = const {},
    int? queryVersion,
  }) {
    if (_accessDenial != null ||
        queryVersion != null && _threadQueryVersions[rootId] != queryVersion) {
      return false;
    }
    final evidenceVersion = queryVersion ?? ++_threadQuerySerial;
    _setThreadQueryVersion(rootId, evidenceVersion);
    _overflowFloors.remove(rootId);
    _clearDeletionUncertainty(rootId, evidenceVersion);
    final resultIds = replies.map((event) => event.id).toSet();
    final missing = queriedIds.difference(resultIds)
      ..removeAll(_localReplyRoots.keys)
      ..removeAll(provisionalReplyIds);
    _rememberDeletionTargets(missing);
    _retireDeferredDeletionTargets(missing);
    _updateWindowStore(
      (store) => ChannelWindowStore(
        pages: store.pages,
        liveOverlay: store.liveOverlay
            .where((event) => !missing.contains(event.id))
            .toList(),
        liveAux: store.liveAux,
        liveThreadSummaries: store.liveThreadSummaries,
      ),
    );
    final retainedIds = cachedThreadReplyIds(rootId);
    final later = _cachedThreadEvents
        .where(
          (event) =>
              event.threadReference.rootId == rootId &&
              retainedIds.contains(event.id) &&
              (!queriedIds.contains(event.id) ||
                  provisionalReplyIds.contains(event.id)) &&
              !resultIds.contains(event.id),
        )
        .toList();
    final current = state.value ?? _lastKnownMessages ?? const <NostrEvent>[];
    final remaining = current
        .where((event) => !missing.contains(event.id))
        .toList();
    _lastKnownMessages = remaining;
    state = AsyncData(remaining);
    final aggregate = {
      ...{for (final event in replies) event.id: event},
      ...{for (final event in later) event.id: event},
    }.values.toList()..sort(compareThreadRepliesChronologically);
    _queryThreadSummaries.remove(rootId);
    _queryThreadSummaries[rootId] = ChannelWindowThreadSummary(
      replyCount: aggregate
          .where((event) => event.threadReference.parentId == rootId)
          .length,
      descendantCount: aggregate.length,
      lastReplyAt: aggregate.isEmpty ? null : aggregate.last.createdAt,
      participantPubkeys: aggregate.reversed
          .map((event) => event.pubkey)
          .toSet()
          .take(5)
          .toList(),
    );
    _reconcileNestedThreadSummaries(rootId, aggregate, evidenceVersion);
    // Metadata is small but still bounded independently of payload retention.
    while (_queryThreadSummaries.length > 2048) {
      _queryThreadSummaries.remove(_queryThreadSummaries.keys.first);
    }
    cacheConfirmedThreadReplies(replies);
    return true;
  }

  /// Caches confirmed thread replies before their optimistic overlay is cleared.
  /// Thread queries must not invalidate themselves as live relay events do.
  void cacheConfirmedThreadReplies(Iterable<NostrEvent> replies) {
    if (_accessDenial != null) return;
    _replyOwnership.record(replies);
    List<NostrEvent>? events;
    for (final reply in _boundedReplies(replies)) {
      if (reply.channelId != channelId ||
          reply.threadReference.parentId == null) {
        throw StateError('Expected a reply in channel $channelId.');
      }
      _mergeWindowEventIntoStore(reply);
      if (!_usingChannelWindow) {
        events ??= state.value ?? _lastKnownMessages ?? const <NostrEvent>[];
        events = _mergeEvent(events, reply);
      }
    }
    if (_usingChannelWindow) {
      events = _withDeepLinkEvents(_windowEvents());
    } else {
      events ??= state.value ?? _lastKnownMessages ?? const <NostrEvent>[];
    }
    events = _boundEventReplies(events);
    _lastKnownMessages = events;
    state = AsyncData(events);
    _confirmIndexedLocalReplies(replies.map((event) => event.id));
    _notifySummaryListeners();
  }

  /// Adds a just-signed outgoing message before the relay acknowledges it.
  /// The live relay echo is deduplicated by event id.
  void addLocalMessage(NostrEvent event) {
    ref.read(pendingLocalMessagesProvider(channelId).notifier).add(event);
    final thread = event.threadReference;
    if (thread.parentId != null) {
      final rootId = thread.rootId;
      if (rootId == null) {
        throw StateError('Reply ${event.id} has a parent but no thread root.');
      }
      _localReplyRoots[event.id] = rootId;
      ref
          .read(
            threadLocalRepliesProvider(
              ThreadRepliesArgs(channelId: channelId, rootId: rootId),
            ).notifier,
          )
          .add(event);
      return;
    }

    final isTimelineRow = EventKind.channelTimelineContentKinds.contains(
      event.kind,
    );
    if (!_usingChannelWindow && isTimelineRow) {
      _updateWindowStore(
        (store) =>
            mergeLiveChannelWindowEvent(store, event, isTimelineRow: true),
      );
    }
    _handleLiveEvent(event, authoritative: false);
  }

  /// Releases rollback ownership after the publish future succeeds.
  /// Accepted replies move into the bounded channel cache even if the relay's
  /// EVENT echo never arrives, so an unobserved thread overlay can dispose.
  void completeLocalMessage(String eventId) {
    final accepted = ref
        .read(pendingLocalMessagesProvider(channelId).notifier)
        .take(eventId);
    if (accepted?.threadReference.parentId != null) {
      cacheConfirmedThreadReplies([accepted!]);
      final root = accepted.threadReference.rootId;
      if (root != null &&
          cachedThreadReplyIds(root).length >= _maxCachedRepliesPerRoot) {
        _queueOverflowSummary(root);
        _notifySummaryListeners();
      }
    }
  }

  /// Rolls back a local message when its publish is rejected or times out.
  void removeLocalMessage(String eventId) {
    final pending = ref
        .read(pendingLocalMessagesProvider(channelId).notifier)
        .take(eventId);
    if (pending == null) return;

    _localReplyRoots.remove(eventId);
    final thread = pending.threadReference;
    if (thread.parentId != null) {
      final rootId = thread.rootId;
      if (rootId == null) {
        throw StateError('Reply $eventId has a parent but no thread root.');
      }
      ref
          .read(
            threadLocalRepliesProvider(
              ThreadRepliesArgs(channelId: channelId, rootId: rootId),
            ).notifier,
          )
          .remove(eventId);
      return;
    }

    _updateWindowStore((store) {
      final nextOverlay = store.liveOverlay
          .where((event) => event.id != eventId)
          .toList();
      if (nextOverlay.length == store.liveOverlay.length) return store;
      return ChannelWindowStore(
        pages: store.pages,
        liveOverlay: nextOverlay,
        liveAux: store.liveAux,
        liveThreadSummaries: store.liveThreadSummaries,
      );
    });

    final current = state.value ?? _lastKnownMessages ?? const <NostrEvent>[];
    final next = current.where((event) => event.id != eventId).toList();
    _lastKnownMessages = next;
    state = AsyncData(next);
  }

  static List<NostrEvent> _mergeEvent(
    List<NostrEvent> current,
    NostrEvent incoming,
  ) {
    if (current.any((e) => e.id == incoming.id)) return current;
    final updated = [...current, incoming];
    updated.sort(compareChannelTimelineEventsChronologically);
    return updated;
  }

  bool _isCurrentInit(int initVersion) => initVersion == _initVersion;

  List<NostrEvent> _windowEvents() => flattenChannelWindowEvents(
    _windowStore,
    notices: _notices.values,
    noticeAux: _noticeAux.values,
  );

  /// Stops live work for a chat that stayed hidden; resume catches it up.
  void _detachLive() {
    _liveDetachTimer?.cancel();
    _liveDetachTimer = null;
    _liveDetached = true;
    // Retire an unfinished init so its subscription can't install later.
    _initVersion++;
    _initInFlight = false;
    _initialWindowQueryInFlight = false;
    _liveSummaryRootsDuringInitialWindowQuery.clear();
    _clearPendingLiveEvents();
    _clearSubscription();
  }

  void _clearSubscription() {
    _unsubscribe?.call();
    _unsubscribe = null;
  }

  bool get reachedOldest => _reachedOldest;

  /// Whether deep-link target [eventId] sits above unloaded history.
  bool isDetachedTarget(String eventId) => _isDetachedTarget(eventId);

  /// Loads specific deep-link targets that may fall outside the newest window.
  /// Each call holds its targets until a matching [releaseDeepLinkEvents],
  /// and shares a read already in flight for any of them.
  Future<void> loadEventsById(Iterable<String> eventIds) async {
    final ids = eventIds.where((id) => id.isNotEmpty).toSet();
    for (final id in ids) {
      _deepLinkHolds.update(id, (holds) => holds + 1, ifAbsent: () => 1);
    }
    if (_accessDenial != null || ids.isEmpty) return;

    final existing = state.value ?? const <NostrEvent>[];
    for (final event in existing) {
      if (ids.contains(event.id)) _deepLinkEvents[event.id] = event;
    }
    ids.removeAll(_deepLinkEvents.keys);
    if (ids.isNotEmpty) await _readDeepLinkEvents(ids);
  }

  /// Ends one [loadEventsById] hold; a target unpins once nothing holds it.
  void releaseDeepLinkEvents(Iterable<String> eventIds) =>
      _releaseDeepLinkHolds(eventIds);

  List<NostrEvent> _withDeepLinkEvents(List<NostrEvent> events) {
    final ids = events.map((event) => event.id).toSet();
    return [
      ...events,
      ..._deepLinkEvents.values.where((event) => ids.add(event.id)),
    ]..sort(compareChannelTimelineEventsChronologically);
  }

  AsyncValue<List<NostrEvent>> get _historyState => state;
  set _historyState(AsyncValue<List<NostrEvent>> value) => state = value;

  /// Concurrent callers share one in-flight page; pages continue one cursor.
  Future<bool> fetchOlder() => _olderInFlight ??= _fetchOlder().whenComplete(
    () => _olderInFlight = null,
  );
}

int _currentUnixSeconds() => DateTime.now().millisecondsSinceEpoch ~/ 1000;

final channelMessagesProvider =
    NotifierProvider.family<
      ChannelMessagesNotifier,
      AsyncValue<List<NostrEvent>>,
      String
    >(ChannelMessagesNotifier.new);
