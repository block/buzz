part of '../channel_messages_provider.dart';

// Channel history keeps partial reply evidence; full threads stay route-scoped.
const _maxCachedRepliesPerRoot = 256;
const _maxCachedReplies = 2048;

extension _ChannelHistoryPagination on ChannelMessagesNotifier {
  Future<ChannelWindowPage> _fetchWindowPage(
    RelaySessionNotifier session,
    ChannelPageCursor? cursor,
  ) async {
    final events = await session.queryRelay([_channelWindowFilter(cursor)]);
    return parseChannelWindowResponse(events, channelId, cursor);
  }

  NostrFilter _channelWindowFilter(ChannelPageCursor? cursor) => NostrFilter(
    kinds: EventKind.channelWindowPageKinds,
    tags: {
      '#h': [channelId],
    },
    limit: 50,
    until: cursor?.createdAt,
    extensions: {
      'top_level': true,
      'include_summaries': true,
      'include_aux': true,
      if (cursor != null) 'before_id': cursor.eventId,
    },
  );

  /// Reads deep-link targets [ids] by ID. A caller's copy in [hints] may be
  /// stale, deleted since, so it is never shown: its target is first looked
  /// for in the newest window, which already leaves deleted rows out. An ID
  /// released or taken by a newer [lookup] while waiting is left to that.
  Future<List<NostrEvent>> _targetEvents(
    Set<String> ids,
    Iterable<NostrEvent> hints,
    Object lookup,
  ) async {
    final window = <NostrEvent>[];
    if (hints.any((event) => ids.contains(event.id))) {
      bool owned(String id) => identical(_deepLinkLookups[id], lookup);
      while (_summaryMounted &&
          _accessDenial == null &&
          _windowRefreshDue &&
          ids.any(owned)) {
        await _initSettled.future;
      }
      if (!_summaryMounted || _accessDenial != null) return const [];
      ids.retainWhere(owned);
      for (final event in _historyState.value ?? const <NostrEvent>[]) {
        if (ids.remove(event.id)) window.add(event);
      }
    }
    if (ids.isEmpty) return window;
    return [
      ...window,
      ...await _summarySession.fetchHistory(
        NostrFilter(
          kinds: EventKind.channelTimelineContentKinds,
          ids: ids.toList(),
          limit: ids.length,
        ),
      ),
    ];
  }

  /// Wakes everything waiting on the end of a history load.
  void _settleInit() {
    if (!_initSettled.isCompleted) _initSettled.complete();
    _initSettled = Completer<void>();
  }

  /// Whether a newest-window read is running or about to start.
  bool get _windowRefreshDue =>
      _initInFlight || _liveDetached || !_sessionConnected;

  bool _isDetachedTarget(String eventId) {
    final event = _deepLinkEvents[eventId];
    final floor = _usingChannelWindow
        ? channelWindowFloor(_windowStore)
        : _legacyHistoryCursor;
    return event != null &&
        floor != null &&
        !_reachedOldest &&
        isOlderThanChannelCursor(event, floor);
  }

  Future<bool> _fetchOlder() async {
    if (_reachedOldest || _initInFlight || _accessDenial != null) return false;
    final initVersion = _initVersion;

    final session = _summarySession;
    if (_usingChannelWindow) {
      final cursor = channelWindowNextCursor(_windowStore);
      if (cursor == null) {
        _reachedOldest = true;
        return false;
      }
      try {
        final pageVersion = ++_threadQuerySerial;
        final page = await _fetchWindowPage(session, cursor);
        if (!_isCurrentInit(initVersion)) return false;
        _windowStore = appendOlderChannelWindow(_windowStore, page);
        _reconcilePageSummaries(page, pageVersion);
        _reachedOldest = !channelWindowHasMore(_windowStore);
        final flattened = _withDeepLinkEvents(_windowEvents());
        _lastKnownMessages = flattened;
        _reconcileRetainedSummaryPayloads(page.rows.map((row) => row.event));
        _historyState = AsyncData(flattened);
        unawaited(_fillNotices());
        return page.rows.isNotEmpty || page.aux.isNotEmpty;
      } catch (error) {
        debugPrint(
          '[ChannelMessagesNotifier] failed to fetch older channel window page for $channelId: $error',
        );
        return false;
      }
    }

    // Retained notification targets are isolated rows, not a history page.
    final oldest = _legacyHistoryCursor;
    if (oldest == null) return false;
    final older = await session.fetchHistory(
      NostrFilters.messages(
        channelId,
        limit: 100,
        until: oldest.createdAt,
        beforeId: oldest.eventId,
      ),
    );
    if (!_isCurrentInit(initVersion)) return false;
    if (older.isEmpty) {
      _reachedOldest = true;
      return false;
    }
    final preceding =
        older.where((event) => isOlderThanChannelCursor(event, oldest)).toList()
          ..sort(compareChannelTimelineEventsChronologically);
    if (preceding.isEmpty) return false;
    _legacyHistoryCursor = _nextCursor(preceding, oldest, 'Channel history');
    final currentIds = _historyState.value?.map((e) => e.id).toSet() ?? {};
    final deduped = preceding.where((e) => !currentIds.contains(e.id)).toList();
    // Advance even when a page consists entirely of previously retained rows.
    _historyState = _historyState.whenData((events) {
      final merged = [...deduped, ...events];
      merged.sort(compareChannelTimelineEventsChronologically);
      _lastKnownMessages = merged;
      return merged;
    });
    return true;
  }
}
