import 'dart:async';
import 'dart:collection';
import 'dart:convert';
import 'dart:isolate';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/crypto/event_signing.dart';
import '../../shared/relay/relay.dart';
import '../../shared/channels/channel_list_snapshot.dart';
import '../../shared/channels/open_channel_directory_storage.dart';
import '../../shared/channels/saved_message_store.dart';
import '../../shared/theme/theme_provider.dart';
import '../../shared/utils/string_utils.dart';
import 'channel.dart';
import 'channel_management_provider.dart'
    show ChannelMember, channelDetailsProvider;
import 'channel_mutes/channel_mutes_provider.dart';
import 'huddle_channel_filter.dart';
import 'saved_channel_page.dart';
import '../../shared/read_state/read_state_provider.dart';
import '../../shared/read_state/read_state_time.dart';
import '../../shared/profile/user_cache_provider.dart';
import 'thread_follows/thread_follows_provider.dart';
import 'unread_badge/is_high_priority_event.dart';
import '../../shared/agents/is_quiet_agent_message.dart';
import 'unread_badge/observed_unread_event.dart';
import 'unread_badge/should_notify_for_event.dart';

part 'channel_directory.dart';
part 'huddle_creation_receipts.dart';
part 'channel_lookup.dart';
part 'channel_unread_deletions.dart';
part 'channel_unread_catch_up.dart';
part 'channel_snapshot.dart';
part 'channel_member_snapshots.dart';
part 'channels_provider_lifecycle.dart';
part 'channel_list_changes.dart';
part 'channels_provider_joins.dart';
part 'channel_thread_follows.dart';
part 'channel_latest_activity.dart';

const _channelTypeOrder = {'stream': 0, 'forum': 1, 'dm': 2};
const _unreadCatchUpLimit = 1000;

/// Relay requests one channel-history batch keeps in flight at most.
const _historyRequestConcurrency = 4;
const _participatedRootIdsPrefix = 'buzz-thread-participation.v1';
const _authoredRootIdsPrefix = 'buzz-thread-authored.v1';

/// Loads the user's channel list from the relay over WebSocket.
///
/// Membership loading resolves kind:39002 events tagged `#p:<my-pubkey>`,
/// then fetches kind:39000 metadata for those channel ids.
///
/// The paginated kind:39000 directory is fetched separately when Browse
/// channels opens, so discovery never delays the main Conversations screen.
/// Live updates are layered on top via chunked subscriptions on the `#h` tag
/// for any visible channel event kind. Chunks stay within the relay's explicit
/// channel cap and incoming events bump `lastMessageAt` for their channel.
class ChannelsNotifier extends AsyncNotifier<List<Channel>> {
  // A list read waits this long after the latest event that may have
  // changed the list, and no longer than [_listReadMaxWait] after the first.
  // Reads start at least [_listReadMinGap] apart.
  static const _listReadQuiet = Duration(seconds: 2);
  static const _listReadMaxWait = Duration(seconds: 10);
  static const _listReadMinGap = Duration(seconds: 10);

  final Map<String, _LiveChunkSubscription> _liveSubscriptionsByChunk = {};
  Future<void> _liveSubscriptionQueue = Future.value();
  Future<void> _unreadCatchUp = Future.value();
  final _homeRoots = _HomeThreadRoots();
  final _completeWindows = <String, _UnreadWindow>{};
  int? _settledUnreadGeneration;
  Completer<void> _unreadReadinessChanged = Completer<void>();
  Set<String> _desiredLiveChannelIds = const {};
  int _subscriptionVersion = 0;
  int _nextLiveChunkGeneration = 0;
  // Closed by the relay for capacity, so retried with backoff.
  final Set<String> _terminallyClosedLiveChunks = {};
  // This client's own confirmed joins and removals that replicas may lag.
  final Set<String> _confirmedJoins = {}, _confirmedRemovals = {};
  // Refused for good, so left alone until the next connection.
  final Set<String> _refusedLiveChunks = {};
  String? _subscriptionRelayBaseUrl;
  // The refresh whose channels the live chunks currently cover.
  _ChannelRefreshFence? _liveFence;
  // Live events that may have changed the channel list, and how many of them
  // the last completed read covered. See [_ChannelListChanges].
  int _channelListChanges = 0;
  int _channelListChangesRead = 0;
  Timer? _listReadQuietTimer;
  Timer? _listReadDeadline;
  Timer? _listReadGap;
  bool _listReadDueAfterGap = false;
  final _listReadRetry = _Backoff();
  // Its own backoff: the list read that retries a catch-up can succeed and
  // restart [_listReadRetry] while the catch-up keeps failing.
  final _unreadCatchUpRetry = _Backoff();
  void Function()? _listNoticesUnsubscribe;
  bool _listNoticesSubscribed = false;
  // Refused for good, so left alone until the next connection.
  bool _listNoticesRefused = false;
  // Closed by the relay and being reopened by RelaySession itself.
  bool _listNoticesInterrupted = false;
  int _listNoticesGeneration = 0;
  final _listNoticesRetry = _Backoff();
  final _liveChunksRetry = _Backoff();
  // Reopened by a retry since the last list read was due.
  bool _listNoticesReopened = false;
  final Set<String> _reopenedLiveChunks = {};
  final Map<String, int> _latestObservedByChannel = {};
  final _activity = _ChannelActivity();

  /// When anyone last posted in [channelId]; see [_ChannelActivity].
  ({bool known, int? at}) activityFor(String channelId) =>
      _activity.lookup(channelId);

  /// Marks [channelId] as shown in an Active section until the result is
  /// called, so the reconnect catch-up reads its activity gap.
  void Function() watchActivity(String channelId) => _activity.watch(channelId);

  // Per channel, when an earlier unread catch-up in this session was sent, and
  // the read timestamp and mute state it used. See [_UnreadCatchUp].
  final Map<String, ({int sentAt, int? readAt, bool muted})>
  _unreadCaughtUpByChannel = {};
  final Map<String, Map<String, ObservedUnreadEvent>>
  _observedUnreadEventsByChannel = {};
  // Touched wherever the two maps above change; highlights memoize on it.
  final _observedUnreadRevisions = ObservedUnreadRevisions();
  final Map<String, Set<String>> _unreadDeletedIdsByChannel = {};
  final Set<String> _unscopedUnreadDeletedIds = {};
  Set<String> _participatedRootIds = {};
  Set<String> _authoredRootIds = {};
  String? _threadInterestPubkey;
  bool _hasLoaded = false;
  bool _hasCachedSnapshot = false;
  bool _needsSnapshotRevalidation = false;
  bool _backgroundRefreshInFlight = false;
  bool _backgroundRefreshQueued = false;
  int _buildGeneration = 0;
  void Function(List<Channel>, Set<String>)? _saveSnapshot;
  String? _memberSnapshotRelayBaseUrl;
  String? _memberSnapshotPubkey;
  Map<String, List<ChannelMember>> _memberSnapshotsByChannelId = const {};
  bool _hasAuthoritativeMemberships = false;
  List<NostrEvent> _directoryMetas = const [];
  // The scope and read times of [_directoryMetas]; a switch resets them.
  final _savedDirectory = _SavedDirectory();
  Set<String> _hiddenDmIds = const {};
  final Set<String> _verifiedHuddleIds = {};
  final Set<String> _checkedHuddleReceiptIds = {};
  bool _huddleReceiptsReading = false;
  List<ChannelData>? _pendingHuddleReceiptMetadata;

  /// Fences directory responses to the relay and identity that requested them.
  late final _ChannelRefreshCoordinator _refreshCoordinator =
      _ChannelRefreshCoordinator.forRef(ref);

  // Expose the notifier's protected Ref and state only to same-library
  // extensions used to keep code below the file-size ratchet.
  Ref get _lifecycleRef => ref;
  AsyncValue<List<Channel>> get _listState => state;
  set _listState(AsyncValue<List<Channel>> value) => state = value;

  /// The member snapshot already returned while loading the channel list.
  ///
  /// Mention autocomplete can use this synchronously while its independent
  /// channel-member refresh is still in flight.
  List<ChannelMember> cachedMembersForChannel(String channelId) =>
      _memberSnapshotsByChannelId[channelId] ?? const [];

  Map<String, int> get latestObservedByChannel =>
      Map.unmodifiable(_latestObservedByChannel);

  Set<String> get hiddenDmIds => Set.unmodifiable(_hiddenDmIds);

  /// Keeps [channel], opened before this list has it, findable by
  /// [channelById] and [channelByIdProvider] until the list has it.
  void rememberOpened(Channel channel) {
    // The open's background refresh may have listed it already.
    if (state.value?.any((listed) => listed.id == channel.id) ?? false) return;
    ref.read(_openedAheadProvider.notifier).remember(channel);
  }

  /// [channelId] from the list, else as it was opened ahead of the list.
  Channel? channelById(String channelId) =>
      state.value?.where((channel) => channel.id == channelId).firstOrNull ??
      ref.read(_openedAheadProvider)[channelId];

  bool get hasLoaded => _hasLoaded;

  /// Whether this scope has a reusable list from memory or local storage.
  /// Remains true during background revalidation and later refreshes.
  bool get hasCachedSnapshot => _hasCachedSnapshot;

  /// Waits for the current list's initial unread history to settle.
  ///
  /// Presentation transitions can await this without blocking ordinary cached
  /// channel rendering. Failure keeps observed unread state and permits landing;
  /// follow a newer refresh if it replaces work we awaited.
  Future<void> waitForUnreadCatchUp() async {
    while (ref.mounted) {
      final changed = _unreadReadinessChanged.future;
      final subscriptions = _liveSubscriptionQueue;
      await subscriptions;
      if (!ref.mounted) return;
      final unread = _unreadCatchUp;
      await unread;
      if (identical(subscriptions, _liveSubscriptionQueue) &&
          identical(unread, _unreadCatchUp) &&
          _settledUnreadGeneration == _subscriptionVersion) {
        return;
      }
      // A disconnected generation has no settled destination history.
      // Wake on reconciliation rather than accepting an older completed future.
      await changed;
    }
  }

  /// Whether a Home swipe can advance a timestamp for this channel.
  ///
  /// The window covers the mute state and read time it was requested with.
  /// An unmute or an earlier read time since then can expose older posts the
  /// window never fetched.
  bool hasCompleteUnreadWindow(String id) {
    final window = _completeWindows[id];
    if (window == null ||
        _settledUnreadGeneration != _subscriptionVersion ||
        window.generation != _subscriptionVersion ||
        window.muted != _mutedChannelIds().contains(id)) {
      return false;
    }
    final readAt = _lifecycleRef.read(readStateProvider).effectiveTimestamp(id);
    return window.baseline <= (readAt ?? -1) + 1;
  }

  Map<String, Map<String, ObservedUnreadEvent>>
  get observedUnreadEventsByChannel => ObservedUnreadSnapshot({
    for (final entry in _observedUnreadEventsByChannel.entries)
      entry.key: UnmodifiableMapView(entry.value),
  }, _observedUnreadRevisions.of);

  @override
  Future<List<Channel>> build() async {
    final buildGeneration = ++_buildGeneration;
    _huddleReceiptsReading = false;
    _pendingHuddleReceiptMetadata = null;
    _backgroundRefreshInFlight = false;
    _backgroundRefreshQueued = false;
    _refreshCoordinator.retireInFlight();
    final relayBaseUrl = ref.watch(relayConfigProvider).baseUrl;
    final pubkey = ref.watch(myPubkeyProvider)?.toLowerCase();
    if (_memberSnapshotRelayBaseUrl != relayBaseUrl ||
        _memberSnapshotPubkey != pubkey) {
      // A cached snapshot is usable only within its relay and identity.
      // Never reuse another community or identity’s in-memory content.
      _hasLoaded = false;
      _hasCachedSnapshot = false;
      _needsSnapshotRevalidation = false;
      _activity.clear();
      _memberSnapshotRelayBaseUrl = relayBaseUrl;
      _memberSnapshotPubkey = pubkey;
      _memberSnapshotsByChannelId = const {};
      _hasAuthoritativeMemberships = false;
      _directoryMetas = const [];
      _savedDirectory.reset();
      _hiddenDmIds = const {};
      _verifiedHuddleIds.clear();
      _checkedHuddleReceiptIds.clear();
      _forgetConfirmedMemberships();
      // Retire any in-flight directory request: its response describes the
      // previous relay or identity and must not reach this scope's state.
      _refreshCoordinator.retireScope();
    }
    final snapshot =
        (_hasLoaded ? state.value : null) ??
        _restoreSnapshot(pubkey, relayBaseUrl);
    if (snapshot != null) _hasCachedSnapshot = true;
    listenSelf((_, next) {
      final listed = next.value;
      if (listed == null || !ref.exists(_openedAheadProvider)) return;
      ref.read(_openedAheadProvider.notifier).dropListed(listed);
    });
    _saveSnapshot = pubkey == null
        ? null
        : _captureSnapshotWriter(pubkey, relayBaseUrl);
    final connected = Completer<void>();
    var connectionVersion = 0;
    final sessionState = ref.read(relaySessionProvider);
    final waitingForInitialConnection =
        sessionState.status != SessionStatus.connected;
    ref.listen(relaySessionProvider, (previous, next) {
      if (next.status != SessionStatus.connected) return;
      if (previous?.status != SessionStatus.connected) {
        connectionVersion++;
        _checkSavedDirectoryOnConnect();
      }
      if (waitingForInitialConnection && !connected.isCompleted) {
        connected.complete();
      } else if (previous?.status != SessionStatus.connected) {
        // A new authenticated connection can change relay admission policy,
        // so this refresh retries anything refused at once, and any later
        // refusal backs off afresh.
        _terminallyClosedLiveChunks.clear();
        _refusedLiveChunks.clear();
        _liveChunksRetry.cancel();
        _listNoticesRetry.cancel();
        if (_listNoticesRefused) {
          _listNoticesRefused = false;
          _listNoticesSubscribed = false;
        }
        // Live events sent while disconnected are not replayed, so the list
        // may have changed. Counting that lets a failed read be retried.
        _channelListChanges++;
        unawaited(_refreshInBackground(queueIfBusy: true));
      }
    });

    // Re-fetch when the app returns to foreground so channels created on
    // another device while mobile was backgrounded appear immediately.
    ref.listen(appForegroundProvider, (_, foreground) {
      if (!foreground) return;
      // Resume is published before the session hears it. Let the session
      // decide first: one that reconnects reconciles when it connects, so
      // refreshing here too would fetch the same list twice.
      final versionBeforeResume = connectionVersion;
      scheduleMicrotask(() {
        if (!ref.mounted) return;
        // A fast reconnect may already have reconciled before this callback.
        if (connectionVersion == versionBeforeResume &&
            ref.read(relaySessionProvider).status == SessionStatus.connected) {
          // As for a reconnect, a failed read is retried.
          final changes = ++_channelListChanges;
          final generation = _buildGeneration;
          unawaited(
            refresh().then((_) {
              if (ref.mounted &&
                  generation == _buildGeneration &&
                  _channelListChangesRead < changes) {
                _listReadRetry.schedule(_readListIfChanged);
              }
            }),
          );
        }
      });
    });

    ref.onDispose(() {
      _buildGeneration++;
      _refreshCoordinator.retireInFlight();
      _clearLiveSubscriptions();
      _latestObservedByChannel.clear();
      _observedUnreadEventsByChannel.clear();
      _observedUnreadRevisions.touchAll();
      _unreadCaughtUpByChannel.clear();
      _completeWindows.clear();
      _homeRoots.clear();
      _unreadDeletedIdsByChannel.clear();
      _unscopedUnreadDeletedIds.clear();
      _cancelListRead();
    });

    if (snapshot != null) {
      // Install local data before starting work that can notify listeners.
      unawaited(
        Future<void>.microtask(() async {
          if (waitingForInitialConnection) await connected.future;
          if (!ref.mounted || buildGeneration != _buildGeneration) return;
          _listenThreadFollows();
          await _refreshInBackground();
        }),
      );
      return snapshot;
    }

    if (sessionState.status != SessionStatus.connected) {
      await connected.future;
    }
    if (!ref.mounted || buildGeneration != _buildGeneration) {
      throw const _StaleChannelRefresh();
    }

    final channels = await _fetch(subscribeLive: true);
    if (ref.mounted) _listenThreadFollows();
    // As on resume, a failed part of the cold read (such as hidden DMs) is
    // retried.
    if (ref.mounted &&
        buildGeneration == _buildGeneration &&
        _channelListChangesRead < _channelListChanges) {
      _listReadRetry.schedule(_readListIfChanged);
    }
    return channels;
  }

  Future<List<Channel>> _fetch({
    bool subscribeLive = false,
    bool fetchLastMessage = true,
    bool fetchDirectory = false,
  }) async {
    final channels = await _fetchChannels(
      subscribeLive: subscribeLive,
      fetchLastMessage: fetchLastMessage,
      fetchDirectory: fetchDirectory,
    );
    _hasLoaded = true;
    return channels;
  }

  Future<List<Channel>> _fetchChannels({
    bool subscribeLive = false,
    bool fetchLastMessage = true,
    bool fetchDirectory = false,
  }) async {
    final myPk = ref.read(myPubkeyProvider);
    if (myPk == null) throw StateError('No signing identity available');
    _loadThreadInterestStores(myPk);
    final saveSnapshot = _saveSnapshot;

    final session = ref.read(relaySessionProvider.notifier);

    // Acquire request ownership before the first relay await. Every channel-list
    // path uses this fence so completion order cannot let an older ordinary,
    // directory, or reconnect refresh replace a newer membership list.
    final fence = await _refreshCoordinator.beginRefresh(
      fetchesDirectory: fetchDirectory,
    );

    // Notices from here on arrive live, so this read covers everything before.
    unawaited(_subscribeChannelListNotices(myPk));
    // Live changes from here on may not be in this read.
    final listChanges = _channelListChanges;

    // Step 1: find the channels I'm a member of via kind:39002.
    final memberships = await _readMemberships(fence, session, myPk);
    final memberChannelIds = memberships
        .map((e) => e.getTagValue('d'))
        .whereType<String>()
        .toSet();

    // Step 2: everything below the membership list depends only on it, so
    // send those reads together instead of one round trip after another. A
    // user with no memberships must still continue to directory discovery.
    final memberChannelIdList = memberChannelIds.toList();
    final memberMetasRequest = memberChannelIds.isEmpty
        ? Future.value(const <NostrEvent>[])
        : session.fetchHistory(
            NostrFilters.channelMetadata(memberChannelIdList),
          );
    final hiddenDmIdsRequest = _fetchHiddenDmIds(session, myPk);
    final huddleStartsRequest = _fetchHuddleStarts(
      session,
      memberChannelIdList,
    );
    final (memberMetas, hiddenDmIds, huddleStarts) = await _fenced(
      fence,
      () async {
        // Future.wait handles every request's failure and rethrows the first
        // one unchanged, as soon as it happens.
        await Future.wait(eagerError: true, [
          memberMetasRequest,
          hiddenDmIdsRequest,
          huddleStartsRequest,
        ]);
        return (
          await memberMetasRequest,
          await hiddenDmIdsRequest,
          await huddleStartsRequest,
        );
      }(),
    );

    // Step 3: fetch the open-channel directory. The relay filters this global
    // kind:39000 query by the caller's access, but the client still rejects
    // private channels and DMs below so discovery fails closed if that contract
    // ever regresses. The composite cursor preserves tied-timestamp rows.
    if (fetchDirectory) {
      final read = await _refreshCoordinator.loadDirectory(session, fence);
      if (read != null) _installFullRead(read, fence.scope);
    }
    final directoryMetas = _directoryMetas;

    // Merge and dedupe by `d` tag. Kind:39000 is parameterized-replaceable,
    // but stale revisions from before the relay's d_tag backfill can linger.
    final dedupedMetas = _latestChannelEvents([
      ...memberMetas,
      ..._directoryMetas,
    ], kind: 39000);
    final parsedMetas = {
      for (final event in dedupedMetas) event: ChannelData.fromEvent(event),
    };
    // Membership discovery already returned the full authoritative rosters.
    // Their owner roles validate Huddle links without downloading them again.
    final huddleBackingIds = huddleBackingChannelIds(huddleStarts, memberships);
    huddleBackingIds.addAll(_verifiedHuddleIds);
    final hiddenDms = hiddenDmIds ?? _hiddenDmIds;
    final visibleMetas = parsedMetas.entries.where((entry) {
      final data = entry.value;
      final isMember = memberChannelIds.contains(data.id);
      if (!isMember &&
          (data.visibility == 'private' || data.channelType == 'dm')) {
        return false;
      }
      if (data.channelType == 'dm' && hiddenDms.contains(data.id)) {
        return false;
      }
      if (isGeneratedHuddleChannel(
        id: data.id,
        name: data.name,
        channelType: data.channelType,
        visibility: data.visibility,
        ttlSeconds: data.ttlSeconds,
      )) {
        return false;
      }
      return !(huddleBackingIds.contains(data.id) &&
          data.channelType == 'stream' &&
          data.visibility == 'private');
    }).toList();

    // Resolve DM participant display names. Extracted into the part file so
    // `channels_provider.dart` stays under the 1200-line ceiling enforced by
    // `just file-size-check`.
    final displayNamesRequest = _resolveDmDisplayNames(
      ref,
      fence,
      parsedMetas.values,
      myPk,
      refreshCached: fetchLastMessage,
    );
    // Latest-message filters depend on channel identity/privacy, not names.
    // Start them alongside profiles, and observe both errors immediately.
    final listed = {
      if (!fetchLastMessage)
        for (final c in state.value ?? const <Channel>[])
          if (c.isMember &&
              (_activity.hasBaseline(c.id) || !_activity.isWatched(c.id)))
            c.id,
    };
    final latestRequested = [
      for (final entry in visibleMetas)
        if (memberChannelIds.contains(entry.value.id) &&
            !entry.value.isArchived &&
            !listed.contains(entry.value.id))
          entry.value,
    ];
    final latestFailedIds = <String>{};
    final latestRead = _activity.beginRead();
    final latestEventsRequest = _fetchLastMessageEvents(
      session,
      latestRequested,
      failedChannelIds: latestFailedIds,
    );
    final (displayNames, latestEvents) = await _fenced(fence, () async {
      await Future.wait(eagerError: true, [
        displayNamesRequest,
        latestEventsRequest,
      ]);
      return (await displayNamesRequest, await latestEventsRequest);
    }());
    // Name resolution may return without a fenced read; check before writing.
    fence.ensureCurrent();
    _cacheMemberSnapshots(memberships, replaceAll: true);
    _hasAuthoritativeMemberships = true;
    // Without the hidden-DM response, keep the DMs hidden before. The read is
    // then incomplete, so it stays counted as unread and is retried.
    if (hiddenDmIds != null) _hiddenDmIds = Set.unmodifiable(hiddenDmIds);

    final channels = <Channel>[];
    for (final entry in visibleMetas) {
      final id = entry.value.id;
      final isMember = memberChannelIds.contains(id);
      final channel = _channelFromMeta(
        entry.key,
        entry.value,
        isMember: isMember,
        displayNames: displayNames,
      );
      // Ephemeral (TTL) channels are surfaced in the list with an
      // `_EphemeralBadge` rendered in `channels_page.dart` — they shouldn't be
      // hidden. Desktop shows them too. Previously dropped here unconditionally,
      // which made TTL channels invisible on iOS even when the user was a member.
      channels.add(channel);
    }

    // Use the membership snapshots already fetched above for both Huddle
    // linkage validation and member-count hydration.
    final memberCounts = _memberCountsByChannelId(memberships);
    for (var i = 0; i < channels.length; i++) {
      final count = memberCounts[channels[i].id];
      if (count != null) {
        channels[i] = channels[i].copyWith(memberCount: count);
      }
    }

    // Step 3: fetch the most recent message per channel to populate lastMessageAt.
    // kind:39000 metadata doesn't carry message timestamps, so channels load with
    // lastMessageAt: null. Reads that keep the list's times fetch only newly
    // listed channels; live delivery keeps the rest current.
    final activeChannels = [
      for (final channel in channels)
        if (channel.isMember && !channel.isArchived) channel,
    ];
    final channelById = {
      for (final channel in activeChannels) channel.id: channel,
    };
    final events = latestEvents?.events;
    final lastMessageMap = <String, int>{};
    // An unavailable batch keeps the timestamps already known rather than
    // installing channels whose latest message looks absent.
    if (events == null) {
      for (final channel in state.value ?? const <Channel>[]) {
        final at = channel.lastMessageAt;
        if (at != null) {
          lastMessageMap[channel.id] = at.millisecondsSinceEpoch ~/ 1000;
        }
      }
    }
    _activity.noteRead(
      latestRead,
      latestRequested.map((c) => c.id),
      latestFailedIds,
      events,
      latestEvents?.authentic ?? const {},
      deletedIds: _deletedAmong(events),
    );
    final mutedChannelIds = _mutedChannelIds();
    for (final event in events ?? const <NostrEvent>[]) {
      final channelId = event.channelId;
      if (channelId == null) continue;
      final channel = channelById[channelId];
      if (channel == null) continue;
      if (!channel.isDm &&
          !shouldNotifyForEvent(
            event,
            myPk,
            mutedChannelIds: mutedChannelIds,
            channelId: channelId,
          )) {
        continue;
      }
      final current = lastMessageMap[channelId];
      if (current == null || event.createdAt > current) {
        lastMessageMap[channelId] = event.createdAt;
      }
    }

    for (var i = 0; i < channels.length; i++) {
      final ts = lastMessageMap[channels[i].id];
      if (ts != null) {
        channels[i] = channels[i].copyWith(
          lastMessageAt: DateTime.fromMillisecondsSinceEpoch(
            ts * 1000,
            isUtc: true,
          ),
        );
      }
    }

    // A directory-only load that landed during the awaits above is newer.
    if (!identical(directoryMetas, _directoryMetas)) {
      _replaceDirectoryChannels(channels);
    }
    _sortChannels(channels);

    // Details are a separate cache. Invalidate changes that would otherwise
    // overwrite fresh Solo identity or archive state when opening a channel.
    // Re-check before the first write that other providers can observe. Every
    // await above is fenced, but the switch can also land in the synchronous
    // gap, so the guard sits immediately before the write rather than only
    // after the await.
    fence.ensureCurrent();

    final prevById = _invalidateChangedDetails(channels, state.value);

    // Layer live delivery onto the already-built snapshot without making EOSE
    // part of the provider's readiness path. Every refresh queues a generation;
    // a later refresh or scope switch retires older queued/in-flight work.
    if (subscribeLive) {
      unawaited(_subscribeLive(channels, fence));
    }
    // Guard the provider-state write in `retryDirectory` and `build`: the
    // caller assigns whatever this returns, so the last check belongs here.
    fence.ensureCurrent();
    if (!fetchLastMessage) {
      // Background list reads retain live timestamps in the persisted
      // snapshot as well as the visible list.
      for (var i = 0; i < channels.length; i++) {
        final previous = prevById[channels[i].id]?.lastMessageAt;
        final fetched = channels[i].lastMessageAt;
        if (previous != null &&
            (fetched == null || previous.isAfter(fetched))) {
          channels[i] = channels[i].copyWith(lastMessageAt: previous);
        }
      }
    }
    // A failed targeted batch also leaves new channels for a full read to date.
    _needsSnapshotRevalidation =
        latestEvents == null ||
        (!fetchLastMessage && _needsSnapshotRevalidation);
    if (latestEvents == null) _listReadRetry.schedule(_readListIfChanged);
    if (hiddenDmIds != null) {
      _channelListChangesRead = max(_channelListChangesRead, listChanges);
    } else {
      _channelListChanges++;
    }
    channels.removeWhere(
      (channel) =>
          channel.channelType == 'stream' &&
          channel.visibility == 'private' &&
          _verifiedHuddleIds.contains(channel.id),
    );
    saveSnapshot?.call(channels, _hiddenDmIds);
    // Publish the list before optional immutable receipt reconciliation.
    final generation = _buildGeneration;
    unawaited(
      Future(
        () => _reconcileHuddleReceipts(
          session,
          parsedMetas.values.toList(),
          generation,
        ),
      ),
    );
    return channels;
  }

  /// Returns null when the batch is unavailable: it hit a relay deadline.
  /// Adds to [failedChannelIds] the channels whose fallback filter failed
  /// another way; the result has none of their events.
  ///
  /// The relay rejects a request whose filters name more than
  /// [kMaxExplicitChannelValues] channels in aggregate, so larger batches are
  /// split into requests within that cap. An [optional] batch has no
  /// fallback: any failed request makes it unavailable.
  Future<List<NostrEvent>?> _fetchChannelHistoryBatch(
    RelaySessionNotifier session,
    List<NostrFilter> filters, {
    required String operation,
    Set<String>? failedChannelIds,
    bool optional = false,
  }) async {
    final requests = <List<NostrFilter>>[];
    var channelValues = 0;
    for (final filter in filters) {
      final values = filter.tags['#h']?.length ?? 0;
      if (requests.isEmpty ||
          channelValues + values > kMaxExplicitChannelValues) {
        requests.add([]);
        channelValues = 0;
      }
      requests.last.add(filter);
      channelValues += values;
    }
    final events = <NostrEvent>[];
    final fallback = <NostrFilter>[];
    var deadline = false;
    for (
      var start = 0;
      start < requests.length;
      start += _historyRequestConcurrency
    ) {
      final wave = requests.sublist(
        start,
        min(start + _historyRequestConcurrency, requests.length),
      );
      final results = await Future.wait(
        wave.map((request) async {
          try {
            return await session.queryRelay(request);
          } catch (error) {
            // Per-filter fallback would re-run the timed-out work another way.
            if (isRelayDeadlineError(error)) {
              deadline = true;
            } else {
              debugPrint(
                '[ChannelsNotifier] batched $operation failed; '
                'using bounded websocket fallback: $error',
              );
            }
            return null;
          }
        }),
      );
      // A request that hit the deadline makes the whole batch unavailable.
      if (deadline) {
        debugPrint('[ChannelsNotifier] batched $operation hit the deadline');
        return null;
      }
      for (final (index, result) in results.indexed) {
        result == null ? fallback.addAll(wave[index]) : events.addAll(result);
      }
    }
    if (fallback.isEmpty) return events;
    if (optional) return null;

    // Fallback starts once every request has settled, so the batch never has
    // more than the request concurrency in flight.
    final fallbackEvents = await _fetchChannelHistoryFallback(
      session,
      fallback,
      failedChannelIds,
    );
    return fallbackEvents == null ? null : [...events, ...fallbackEvents];
  }

  Future<List<NostrEvent>?> _fetchChannelHistoryFallback(
    RelaySessionNotifier session,
    List<NostrFilter> filters,
    Set<String>? failedChannelIds,
  ) async {
    final events = <NostrEvent>[];
    var deadline = false;
    for (
      var start = 0;
      start < filters.length;
      start += _historyRequestConcurrency
    ) {
      // Stop sending once a filter hit the deadline; partial events are not
      // a result.
      if (deadline) return null;
      final end = min(start + _historyRequestConcurrency, filters.length);
      final results = await Future.wait(
        filters.sublist(start, end).map((filter) async {
          try {
            return await session.fetchHistory(filter);
          } catch (error) {
            // A timed-out filter makes the batch unavailable, not empty.
            if (isRelayDeadlineError(error)) {
              deadline = true;
            } else {
              failedChannelIds?.addAll(filter.tags['#h'] ?? const []);
            }
            return const <NostrEvent>[];
          }
        }),
      );
      for (final result in results) {
        events.addAll(result);
      }
    }
    if (deadline) return null;
    return events;
  }

  /// Build a [Channel] from a kind:39000 metadata event.
  ///
  /// [displayNames] maps lowercase participant pubkey → resolved label and is
  /// used to populate [Channel.participants] for DMs so [Channel.displayLabel]
  /// can render real names instead of the relay-canonical "DM" name.
  Channel _channelFromMeta(
    NostrEvent event,
    ChannelData data, {
    required bool isMember,
    Map<String, String> displayNames = const {},
  }) {
    final participants = data.channelType == 'dm'
        ? [
            for (final pk in data.participantPubkeys)
              displayNames[pk.toLowerCase()] ?? shortPubkey(pk),
          ]
        : const <String>[];
    return Channel(
      id: data.id,
      name: data.name,
      channelType: data.channelType,
      labels: data.labels,
      visibility: data.visibility,
      description: data.description,
      topic: data.topic,
      createdBy: data.creator ?? event.pubkey,
      createdAt: data.createdAt,
      memberCount: 0,
      lastMessageAt: null,
      // `archivedAt` doubles as both the archived-state flag and the timestamp.
      // The kind:39000 metadata only carries `["archived", "true"]`, not the
      // moment of archival, so we stamp the event's `createdAt` — that's when
      // the relay republished the metadata, which is the closest signal we have.
      archivedAt: data.isArchived
          ? DateTime.fromMillisecondsSinceEpoch(
              event.createdAt * 1000,
              isUtc: true,
            )
          : null,
      participants: participants,
      participantPubkeys: data.participantPubkeys,
      isMember: isMember,
      ttlSeconds: data.ttlSeconds,
      ttlDeadline: data.ttlDeadline,
      isUnlisted: data.isUnlisted,
      joinsAsGuest: data.joinsAsGuest,
    );
  }

  void _publishUnreadCatchUp(Map<String, int> recordedAtByChannel) {
    state = state.whenData(
      (channels) => [
        for (final channel in channels)
          _advanceLastMessageAt(channel, recordedAtByChannel[channel.id]),
      ],
    );
  }

  void _handleLiveEvent(NostrEvent event) {
    if (_noteChannelChange(event) &&
        event.kind == EventKind.nip29EditMetadata) {
      return;
    }
    if (_applyUnreadDeletion(event)) {
      _activity.forgetHeads(_deletionTargets(event));
      state = state.whenData((channels) => List<Channel>.of(channels));
      return;
    }
    final channelId = event.channelId;
    if (channelId == null) return;
    _applySavedMessageEdit(event, channelId);

    final myPk = ref.read(myPubkeyProvider);
    final mutedChannelIds = _mutedChannelIds();

    state = state.whenData((channels) {
      final idx = channels.indexWhere((c) => c.id == channelId);
      if (idx == -1) {
        refresh();
        return channels;
      }
      final updated = List<Channel>.of(channels);
      final channel = updated[idx];
      if (EventKind.channelMessageEventKinds.contains(event.kind)) {
        _activity.noteLive(event);
      }

      _noteThreadEvent(event, channel.id, myPk);

      if (myPk != null &&
          shouldNotifyForEvent(
            event,
            myPk,
            participatedRootIds: _participatedRootIds,
            followedRootIds: _followedRootIds(),
            authoredRootIds: _authoredRootIds,
            mutedRootIds: _unfollowedRootIds(channel),
            mutedChannelIds: mutedChannelIds,
            channelId: channel.id,
          ) &&
          _recordUnreadEvent(channel, event, myPk)) {
        final eventTime = DateTime.fromMillisecondsSinceEpoch(
          event.createdAt * 1000,
          isUtc: true,
        );
        if (channel.lastMessageAt == null ||
            eventTime.isAfter(channel.lastMessageAt!)) {
          updated[idx] = channel.copyWith(lastMessageAt: eventTime);
        }
      }

      return updated;
    });
  }

  Set<String> _mutedChannelIds() => {
    for (final entry in ref.read(channelMutesProvider).store.channels.entries)
      if (entry.value.muted) entry.key,
  };

  void _loadThreadInterestStores(String pubkey) {
    final normalizedPubkey = pubkey.toLowerCase();
    if (_threadInterestPubkey == normalizedPubkey) return;
    _threadInterestPubkey = normalizedPubkey;
    try {
      final prefs = ref.read(savedPrefsProvider);
      _participatedRootIds = _readRootIdSet(
        prefs.getString('$_participatedRootIdsPrefix:$normalizedPubkey'),
      );
      _authoredRootIds = _readRootIdSet(
        prefs.getString('$_authoredRootIdsPrefix:$normalizedPubkey'),
      );
    } catch (_) {
      _participatedRootIds = {};
      _authoredRootIds = {};
    }
  }

  /// Adds [event]'s thread to the in-memory interest sets; true when new.
  /// Callers persist with [_writeThreadInterestStores], once per batch: each
  /// write re-encodes both whole sets on the main thread.
  bool _addSelfThreadInterest(NostrEvent event) {
    final ref = event.threadReference;
    final target = ref.rootId != null ? _participatedRootIds : _authoredRootIds;
    return target.add(ref.rootId ?? event.id);
  }

  void _writeThreadInterestStores(String pubkey) {
    final normalizedPubkey = pubkey.toLowerCase();
    try {
      final prefs = ref.read(savedPrefsProvider);
      prefs.setString(
        '$_participatedRootIdsPrefix:$normalizedPubkey',
        _encodeRootIdSet(_participatedRootIds),
      );
      prefs.setString(
        '$_authoredRootIdsPrefix:$normalizedPubkey',
        _encodeRootIdSet(_authoredRootIds),
      );
    } catch (_) {
      // Ignore storage failures; in-memory interest still works this session.
    }
  }

  void clearObservedUnreadForChannel(String channelId) {
    _latestObservedByChannel.remove(channelId);
    if (_observedUnreadEventsByChannel.remove(channelId) != null) {
      _observedUnreadRevisions.touch(channelId);
    }
    state = state.whenData((channels) => List<Channel>.of(channels));
  }

  void clearObservedUnreadCoveredByRead(String channelId, int readAt) {
    final latest = _latestObservedByChannel[channelId];
    if (latest != null && latest <= readAt) {
      clearObservedUnreadForChannel(channelId);
    }
  }

  /// Reads the list again, keeping existing state on transient failure.
  Future<void> _readListInBackground() async {
    try {
      final sessionState = ref.read(relaySessionProvider);
      final channels = await _fetch(
        subscribeLive: sessionState.status == SessionStatus.connected,
        fetchLastMessage: false,
        fetchDirectory: false,
      );
      state = AsyncData(channels);
    } on _StaleChannelRefresh {
      return;
    } catch (error) {
      debugPrint('[ChannelsNotifier] background list read failed: $error');
      // The list may have changed since the last good read, so count this one
      // as unread to have it retried.
      _channelListChanges++;
    }
  }

  /// Fetches current memberships for decisions that cannot use cached data.
  ///
  /// Unlike background refresh, failures (including disconnection or a retired
  /// request) propagate. Cached UI state stays visible while the request runs.
  Future<List<Channel>> fetchFresh({bool fetchDirectory = false}) async {
    final generation = _buildGeneration;
    try {
      await future;
    } catch (_) {
      // A failed initial list must not prevent an explicit network retry.
    }
    if (!ref.mounted || generation != _buildGeneration) {
      throw const _StaleChannelRefresh();
    }
    if (ref.read(relaySessionProvider).status != SessionStatus.connected) {
      throw StateError('Connect to the community before refreshing channels.');
    }
    final channels = await _fetch(
      subscribeLive: true,
      fetchDirectory: fetchDirectory,
    );
    state = AsyncData(channels);
    return channels;
  }

  /// Best-effort refresh of memberships and, optionally, the open directory.
  /// Keeps usable UI state on failure. Decisions requiring fresh membership
  /// must use [fetchFresh] to receive the fetch error instead.
  Future<void> refresh({bool fetchDirectory = false}) async {
    final sessionState = ref.read(relaySessionProvider);
    // Don't attempt to fetch when the session isn't connected — fetchHistory
    // would send REQs over an unauthenticated socket that either time out
    // (returning empty results) or get cancelled on disconnect, replacing the
    // cached channel list with [] or an error. Wait for `build()` to re-run
    // when the session transitions to connected.
    if (sessionState.status != SessionStatus.connected) return;
    try {
      await fetchFresh(fetchDirectory: fetchDirectory);
    } on _StaleChannelRefresh {
      return;
    } catch (error, stackTrace) {
      // A refresh failure cannot make already-fetched content disappear.
      if (state.value == null) {
        state = AsyncError(error, stackTrace);
      } else {
        debugPrint(
          '[ChannelsNotifier] refresh failed; retaining cached list: $error',
        );
      }
    }
  }

  /// Reads [channelId]'s kind:39000 metadata so a link can open a channel
  /// that is not in the loaded list.
  ///
  /// The loaded list holds member channels and, after Browse, the open
  /// directory. A link can name an open channel outside both. The relay
  /// filters the read by the caller's access, so call this only on a
  /// connected session. Like directory discovery, a private channel or DM
  /// opens only from the member list. Returns null when no channel qualifies.
  Future<Channel?> fetchOpenChannel(String channelId) async {
    final metas = await ref
        .read(relaySessionProvider.notifier)
        .fetchHistory(NostrFilters.channelMetadata([channelId]));
    final latest = _latestChannelEvents(
      metas,
      kind: 39000,
    ).where((event) => event.getTagValue('d') == channelId).firstOrNull;
    if (latest == null) return null;
    final data = ChannelData.fromEvent(latest);
    if (data.visibility == 'private' || data.channelType == 'dm') return null;
    return _channelFromMeta(latest, data, isMember: false);
  }

  /// Makes the directory available to a reader that just opened: restores
  /// the saved copy or reads the whole directory, then checks the relay for
  /// changes in the background, on the next connect when disconnected (see
  /// [_ChannelsNotifierDirectory]).
  Future<void> ensureDirectoryLoaded() async {
    final directoryState = ref.read(channelDirectoryLoadStatusProvider);
    final scope = channelDirectoryScope(
      ref.read(relayConfigProvider).baseUrl,
      ref.read(myPubkeyProvider),
    );
    if (directoryState.scope == scope &&
        directoryState.status == ChannelDirectoryLoadStatus.loading) {
      return;
    }
    if (!await _restoreSavedDirectory(scope)) {
      await retryDirectory(directoryOnly: true);
      return;
    }
    _checkSavedDirectoryWhenConnected();
  }

  /// Retries channel discovery while retaining the current channel list.
  ///
  /// With [directoryOnly], a list that has loaded its memberships reads only
  /// the directory again; joined channels keep their entries.
  Future<void> retryDirectory({bool directoryOnly = false}) async {
    final directoryStatus = ref.read(
      channelDirectoryLoadStatusProvider.notifier,
    );
    final scope = channelDirectoryScope(
      ref.read(relayConfigProvider).baseUrl,
      ref.read(myPubkeyProvider),
    );
    final directoryState = ref.read(channelDirectoryLoadStatusProvider);
    if (directoryState.scope == scope &&
        directoryState.status == ChannelDirectoryLoadStatus.loading) {
      return;
    }
    if (ref.read(relaySessionProvider).status != SessionStatus.connected) {
      directoryStatus.markError(scope);
      return;
    }
    // This attempt replaces the last failure before anything can retire it,
    // so a displaced attempt never reports the old error (beginRefresh clears
    // it too, for other entry points, but only after a yield).
    if (directoryStatus.hasFailed(scope)) directoryStatus.markIdle(scope);
    // Let a pending first load finish, as fetchFresh does. This request
    // would retire it, and its late failure would replace the list.
    final generation = _buildGeneration;
    try {
      await future;
    } catch (_) {
      // A failed first load must not prevent the directory request.
    }
    if (!ref.mounted || generation != _buildGeneration) return;
    final previousChannels = state.value;
    if (directoryOnly && _hasLoaded && previousChannels != null) {
      // The list has its memberships, so only the directory is read again.
      final saveSnapshot = _saveSnapshot;
      final channels = await _loadDirectoryOnly(() => state.value);
      if (channels == null) return;
      state = AsyncData(channels);
      saveSnapshot?.call(channels, _hiddenDmIds);
      return;
    }
    try {
      state = AsyncData(
        await _fetch(
          subscribeLive: true,
          // Live subscriptions keep a loaded list's latest-message times.
          fetchLastMessage: previousChannels == null,
          fetchDirectory: true,
        ),
      );
    } on _StaleChannelRefresh {
      // A community or identity switch retired this request. Its response
      // describes a scope the user has left, so write neither the channel list
      // nor the load status; the new scope owns both now.
      return;
    } catch (error, stackTrace) {
      directoryStatus.markError(scope);
      state = previousChannels == null
          ? AsyncError(error, stackTrace)
          : AsyncData(previousChannels);
    }
  }
}

final channelsProvider = AsyncNotifierProvider<ChannelsNotifier, List<Channel>>(
  ChannelsNotifier.new,
);
