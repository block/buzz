part of '../channel_messages_provider.dart';

typedef _QueuedLiveEvent = ({
  int initVersion,
  NostrEvent event,
  SavedMessageScope? cacheScope,
});

extension _ChannelLiveDelivery on ChannelMessagesNotifier {
  /// Enqueues a live relay event to be merged and published once in the
  /// microtask immediately following the relay session's 16 ms flush callback.
  void _enqueueLiveEvent(
    int initVersion,
    NostrEvent event,
    SavedMessageScope? cacheScope,
  ) {
    _pendingLiveEvents.add((
      initVersion: initVersion,
      event: event,
      cacheScope: cacheScope,
    ));
    if (_liveFlushScheduled) return;
    _liveFlushScheduled = true;
    Future.microtask(_flushPendingLiveEvents);
  }

  void _clearPendingLiveEvents() {
    _pendingLiveEvents.clear();
  }

  /// Drains any buffered live events synchronously. Called from the single
  /// store-mutation choke point so synchronous re-entry never inverts order.
  void _drainPendingLiveEvents() {
    if (_flushingLiveEvents || _pendingLiveEvents.isEmpty) return;
    _flushPendingLiveEvents();
  }

  void _flushPendingLiveEvents() {
    _liveFlushScheduled = false;
    if (!_summaryMounted || _pendingLiveEvents.isEmpty) return;

    final queued = List<_QueuedLiveEvent>.of(_pendingLiveEvents);
    _pendingLiveEvents.clear();

    final events = <NostrEvent>[];
    final pruneDeletedByScope = <SavedMessageScope, Set<String>>{};
    final pruneEditedByScope = <SavedMessageScope, Set<String>>{};

    for (final item in queued) {
      if (!_isCurrentInit(item.initVersion) || _accessDenial != null) continue;
      final event = item.event;
      final cacheScope = item.cacheScope;
      if (cacheScope != null &&
          (event.channelId == null || event.channelId == channelId) &&
          (event.kind == EventKind.deletion ||
              event.kind == EventKind.nip29DeleteEvent ||
              event.kind == EventKind.streamMessageEdit)) {
        final targetMap = event.kind == EventKind.streamMessageEdit
            ? pruneEditedByScope
            : pruneDeletedByScope;
        final targets = targetMap[cacheScope] ??= <String>{};
        for (final tag in event.tags) {
          if (tag.length > 1 && tag[0] == 'e') targets.add(tag[1]);
        }
      }
      events.add(event);
    }

    for (final entry in pruneDeletedByScope.entries) {
      _pruneSavedTargets(entry.key, entry.value, edited: false);
    }
    for (final entry in pruneEditedByScope.entries) {
      _pruneSavedTargets(entry.key, entry.value, edited: true);
    }

    if (events.isEmpty) return;
    _applyLiveEvents(events);
  }

  void _applyLiveEvents(
    List<NostrEvent> events, {
    bool authoritative = true,
    int? summaryVersion,
  }) {
    if (_accessDenial != null || events.isEmpty) return;
    _drainPendingLiveEvents();

    final previousFlushing = _flushingLiveEvents;
    final previousSuppressSummary = _suppressSummaryNotify;
    _flushingLiveEvents = true;
    _suppressSummaryNotify = true;

    var eventsChanged = false;
    var summariesChanged = false;
    var addedReplyToOverlay = false;
    final liveRepliesByThreadRoot = <String, List<NostrEvent>>{};
    final overflowCandidateRoots = <String>{};
    final confirmedEventIds = <String>[];
    final confirmedLocalRepliesByRoot = <String, Set<String>>{};
    final deletedTargetsForLocalConfirm = <String>{};

    final hasDeletions =
        authoritative &&
        events.any(
          (event) =>
              event.kind == EventKind.deletion ||
              event.kind == EventKind.nip29DeleteEvent,
        );
    final runningBefore = hasDeletions
        ? List<NostrEvent>.of(_lastKnownMessages ?? const <NostrEvent>[])
        : null;

    List<NostrEvent>? legacyEvents;
    Set<String>? legacyIds;
    var legacyChanged = false;

    try {
      for (final event in events) {
        if (_accessDenial != null) break;
        _replyOwnership.record([event]);

        if (EventKind.channelTimelineContentKinds.contains(event.kind)) {
          final thread = event.threadReference;
          if (thread.parentId != null) {
            if (thread.rootId case final rootId?) {
              (liveRepliesByThreadRoot[rootId] ??= <NostrEvent>[]).add(event);
            }
            if (thread.parentId case final parentId?) {
              if (parentId != thread.rootId) {
                (liveRepliesByThreadRoot[parentId] ??= <NostrEvent>[]).add(
                  event,
                );
              }
            }
          }
        }

        if (event.kind == EventKind.channelThreadSummary &&
            addedReplyToOverlay) {
          _trimReplyOverlay();
          addedReplyToOverlay = false;
        }

        // A live summary can race the initial channel-window query. Buffer it
        // in the window store even before that query installs its first page,
        // rather than treating metadata as an ordinary websocket event.
        if (event.kind == EventKind.channelThreadSummary &&
            !_usingChannelWindow) {
          final rootId = _initialWindowQueryInFlight
              ? event.getTagValue('e')
              : null;
          if (_mergeWindowEventIntoStore(
            event,
            summaryVersion: summaryVersion,
            deferTrimAndReconcile: true,
          )) {
            if (rootId != null) {
              _liveSummaryRootsDuringInitialWindowQuery.add(rootId);
            }
            if (!_initInFlight) {
              summariesChanged = true;
            }
            _reconcileLiveSummaryPayloads(event);
            if (event.getTagValue('e') case final root?) {
              overflowCandidateRoots.remove(root);
            }
          }
          continue;
        }

        if (_usingChannelWindow) {
          if (_mergeWindowEventIntoStore(
            event,
            summaryVersion: summaryVersion,
            deferTrimAndReconcile: true,
          )) {
            if (event.kind == EventKind.channelThreadSummary) {
              summariesChanged = true;
              _reconcileLiveSummaryPayloads(event);
              if (event.getTagValue('e') case final root?) {
                overflowCandidateRoots.remove(root);
              }
            } else {
              eventsChanged = true;
              if (EventKind.channelTimelineContentKinds.contains(event.kind) &&
                  event.threadReference.parentId != null) {
                addedReplyToOverlay = true;
              }
            }
          }
        } else {
          if (legacyEvents == null) {
            legacyEvents = List<NostrEvent>.of(
              _historyState.value ?? _lastKnownMessages ?? const <NostrEvent>[],
            );
            legacyIds = {for (final existing in legacyEvents) existing.id};
          }
          if (legacyIds!.add(event.id)) {
            legacyEvents.add(event);
            // Summary and deletion reconciliation below read the cached
            // list, so let them see this batch's events as they arrive.
            _lastKnownMessages = legacyEvents;
            legacyChanged = true;
          }
        }

        final rootId = event.threadReference.rootId;
        if (event.threadReference.parentId != null && rootId != null) {
          overflowCandidateRoots.add(rootId);
        }

        if (authoritative) {
          if (event.kind == EventKind.deletion ||
              event.kind == EventKind.nip29DeleteEvent) {
            final targets = event.tags
                .where((tag) => tag.length > 1 && tag[0] == 'e')
                .map((tag) => tag[1])
                .toSet();
            if (targets.isNotEmpty) {
              _refreshDeletedSummaries(targets, runningBefore!);
              deletedTargetsForLocalConfirm.addAll(targets);
              summariesChanged = true;
            }
          }
          _localReplyRoots.remove(event.id);
          confirmedEventIds.add(event.id);
          final thread = event.threadReference;
          if (thread.parentId != null && thread.rootId != null) {
            (confirmedLocalRepliesByRoot[thread.rootId!] ??= <String>{}).add(
              event.id,
            );
          }
        }

        runningBefore?.add(event);
      }

      if (addedReplyToOverlay) {
        _trimReplyOverlay();
      }

      if (_usingChannelWindow) {
        if (eventsChanged) {
          final windowEvents = _windowEvents();
          final flattened = _deepLinkEvents.isEmpty
              ? windowEvents
              : _withDeepLinkEvents(windowEvents);
          _lastKnownMessages = flattened;
          _historyState = AsyncData(flattened);
        }
      } else if (legacyChanged) {
        legacyEvents!.sort(compareChannelTimelineEventsChronologically);
        final merged = _boundEventReplies(legacyEvents);
        _lastKnownMessages = merged;
        _historyState = AsyncData(merged);
      }

      for (final root in overflowCandidateRoots) {
        if (cachedThreadReplyIds(root).length >= _maxCachedRepliesPerRoot) {
          _queueOverflowSummary(root);
          summariesChanged = true;
        }
      }
    } finally {
      _flushingLiveEvents = previousFlushing;
      _suppressSummaryNotify = previousSuppressSummary;
    }

    if (summariesChanged) {
      _deferredSummaryNotify = true;
    }
    if (!_suppressSummaryNotify && _deferredSummaryNotify) {
      _deferredSummaryNotify = false;
      _notifySummaryListeners();
    }

    // Fold live replies into any open thread once per flush without
    // re-querying the relay. Reconnects and manual refreshes still refetch via
    // threadRepliesProvider.
    for (final entry in liveRepliesByThreadRoot.entries) {
      _foldLiveThreadReplies(entry.key, entry.value);
    }

    // Confirm local overlays after the reply has been stored so clearing its
    // overlay cannot disable its root.
    if (deletedTargetsForLocalConfirm.isNotEmpty) {
      _confirmIndexedLocalReplies(deletedTargetsForLocalConfirm);
    }
    if (confirmedEventIds.isNotEmpty) {
      _confirmLocalMessages(confirmedEventIds);
    }
    for (final entry in confirmedLocalRepliesByRoot.entries) {
      _confirmLocalThreadReplies(entry.key, entry.value);
    }
  }
}
