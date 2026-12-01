import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:shared_preferences/shared_preferences.dart';
import 'package:uuid/uuid.dart';

import '../../../shared/crypto/nip44.dart';
import '../../../shared/relay/read_state_snapshot.dart';
import '../../../shared/relay/relay.dart';
import '../../../shared/read_state/read_state_time.dart';
import 'channel_sections_storage.dart';
import 'workspace_layout.dart';
import '../../../shared/me/me_groups.dart';

part 'workspace_filing_sync.dart';

const _uuid = Uuid();

class ChannelSectionsCrypto {
  final Uint8List _conversationKey;

  ChannelSectionsCrypto(String nsec, String pubkey)
    : _conversationKey = _deriveKey(nsec, pubkey);

  static Uint8List _deriveKey(String nsec, String pubkey) {
    final privkeyHex = nostr.Nip19.decode(payload: nsec).data;
    return getConversationKey(privkeyHex, pubkey);
  }

  String encrypt(String plaintext, {int maxBytes = 65535}) =>
      nip44Encrypt(_conversationKey, plaintext, maxBytes: maxBytes);

  String decrypt(String ciphertext) =>
      nip44Decrypt(_conversationKey, ciphertext);
}

class ChannelSectionsManager {
  final String pubkey;
  final String relayUrl;
  final ChannelSectionsStorage _storage;
  final ChannelSectionsCrypto _crypto;
  final RelaySessionNotifier? _relaySession;
  final SignedEventRelay? _signedEventRelay;
  final bool _remoteEnabled;
  final VoidCallback _onChanged;

  ChannelSectionStore _store;

  /// The Team layout as last read from or accepted by the relay, without
  /// unpublished edits: what desktop imports once it saves a unified layout.
  late ChannelSectionStore _confirmed;
  ChannelSectionStore? _lastPublishedStore;

  /// Desktop's unified layout head. Once one exists, desktop no longer reads
  /// `channel-sections` edits, so this manager stops making them.
  Future<void> _filing = Future.value();
  Timer? _filingRetry;
  final _backgroundFilings = <String>{};
  final NostrEvent? Function()? latestSolo;
  bool _checkingLegacy = false;
  bool _checkingCapability = false;
  bool supportsFiling = false;
  final SharedPreferences _prefs;
  WorkspaceRecord? _workspace;
  String? _workspacePlaintext;
  int _workspaceCreatedAt = 0;
  String _workspaceEventId = '';
  Timer? _publishDebounce;
  int _lastRemoteCreatedAt = 0;
  String? _lastRemoteEventId;
  void Function()? _unsubscribe;
  bool _disposed = false;

  /// Base delay for the startup-sync retry backoff. Overridable in tests.
  final Duration _startupRetryBaseDelay;
  Timer? _startupRetryTimer;
  int _startupRetryAttempt = 0;
  bool _startupFetchSucceeded = false;
  bool _caughtUpSinceSubscribe = false;
  int _failedPreflights = 0;
  Future<void>? _syncInFlight;
  bool _syncAgain = false;
  int _subscriptionGeneration = 0;
  int _localRevision = 0;
  bool _publishPending = false;

  ChannelSectionsManager({
    required this.pubkey,
    this.latestSolo,
    required this.relayUrl,
    required SharedPreferences prefs,
    required ChannelSectionsCrypto crypto,
    required RelaySessionNotifier? relaySession,
    required SignedEventRelay? signedEventRelay,
    required bool remoteEnabled,
    required VoidCallback onChanged,
    @visibleForTesting
    Duration startupRetryBaseDelay = const Duration(seconds: 2),
  }) : _prefs = prefs,
       _storage = ChannelSectionsStorage(prefs),
       _crypto = crypto,
       _relaySession = relaySession,
       _signedEventRelay = signedEventRelay,
       _remoteEnabled = remoteEnabled,
       _onChanged = onChanged,
       _startupRetryBaseDelay = startupRetryBaseDelay,
       _store = ChannelSectionsStorage(prefs).read(pubkey, relayUrl) {
    _confirmed = _store;
    final cached = _storage.readWorkspace(pubkey, relayUrl);
    if (cached != null) {
      try {
        _workspace = WorkspaceRecord.decode(cached.plaintext);
        _workspacePlaintext = cached.plaintext;
        _workspaceCreatedAt = cached.createdAt;
        _workspaceEventId = cached.eventId;
      } on FormatException {
        // A record this build cannot read waits for the relay head.
      }
    }
  }

  ChannelSectionStore get store => _store;
  WorkspaceRecord? get workspace => _workspace;

  /// Legacy group edits reach desktop only until it saves a unified layout.
  bool get _editable => !_disposed && _workspace == null;

  Future<void> initialize() async {
    if (_disposed) return;

    if (!_remoteEnabled || _relaySession == null) {
      _onChanged();
      return;
    }

    unawaited(_discoverFiling());
    await _syncWithRelay();
    _resumeFilings();
    _onChanged();
  }

  /// Re-reads the retained head once, e.g. on app foreground resume, to catch
  /// an EVENT a healthy socket never delivered. Skipped while a local edit is
  /// pending and discarded if one lands before the read returns.
  void refreshFromRelay() {
    if (_disposed || !_remoteEnabled) return;
    if (!supportsFiling) unawaited(_discoverFiling());
    final revision = _localRevision;
    final legacyCurrent = !_publishPending;
    unawaited(
      _fetchAndMerge(
        isCurrent: () =>
            legacyCurrent && revision == _localRevision && !_publishPending,
      ),
    );
  }

  /// One startup-sync attempt: fetch the remote blob, then start the live
  /// subscription. Either step can lose a transient race on cold start (the
  /// relay rate-limits the burst of per-channel subscriptions and rejects
  /// with `rate-limited: quota exceeded`) — retry with backoff instead of
  /// silently giving up, which left desktop-created groups invisible until
  /// an unrelated refetch.
  ///
  /// Retries are intentionally unbounded for the manager's lifetime: this
  /// sync must eventually land for groups to appear at all, and at the 30s
  /// delay ceiling a persistent retry is cheap. Do not "fix" this into a
  /// bounded loop — giving up permanently is the exact bug this replaces.
  Future<void> _syncWithRelay() {
    if (_disposed) return Future.value();
    final inFlight = _syncInFlight;
    if (inFlight != null) {
      _syncAgain = true;
      return inFlight;
    }

    final sync = _runSyncWithRelay();
    _syncInFlight = sync;
    return sync.whenComplete(() {
      _syncInFlight = null;
      if (_disposed || !_syncAgain) return;
      _syncAgain = false;
      unawaited(_syncWithRelay());
    });
  }

  Future<void> _runSyncWithRelay() async {
    if (!_startupFetchSucceeded) {
      final fetched = await _fetchAndMerge();
      if (_disposed) return;
      _startupFetchSucceeded = fetched;
    }

    final wasSubscribed = _unsubscribe != null;
    final subscribed = wasSubscribed || await _startLiveSubscription();
    if (_disposed) return;
    // Read again only when the live replay did not complete: a head saved
    // between the first read and the subscription would otherwise wait for
    // the next resume.
    if (subscribed && !_caughtUpSinceSubscribe && _startupFetchSucceeded) {
      _caughtUpSinceSubscribe = await _fetchAndMerge();
      if (_disposed) return;
    }

    if (!_startupFetchSucceeded || !subscribed || !_caughtUpSinceSubscribe) {
      _scheduleStartupRetry();
    } else {
      // Fully recovered — later transient failures (e.g. a late relay
      // CLOSED) start backing off from the base delay again instead of the
      // ceiling the cold start climbed to.
      _startupRetryAttempt = 0;
    }
  }

  void _scheduleStartupRetry() {
    if (_disposed) return;
    _startupRetryTimer?.cancel();
    // The inner shift cap is overflow protection, not the delay policy: the
    // consecutive-failure counter is unbounded, and an unchecked `<<`
    // past 62 wraps negative, which would make the Timer fire immediately in
    // a hot loop. At the default 2s base the outer 30s clamp is what callers
    // actually observe (2s, 4s, …, 30s); the shift cap only bites for the
    // tiny injected bases used in tests.
    final delayMs = min(
      _startupRetryBaseDelay.inMilliseconds << min(_startupRetryAttempt, 5),
      30000,
    );
    _startupRetryAttempt++;
    debugPrint(
      '[ChannelSectionsManager] startup sync incomplete; '
      'retrying in ${delayMs}ms (attempt $_startupRetryAttempt)',
    );
    _startupRetryTimer = Timer(Duration(milliseconds: delayMs), () {
      _startupRetryTimer = null;
      unawaited(
        _syncWithRelay().then((_) {
          if (!_disposed) _onChanged();
        }),
      );
    });
  }

  void dispose({bool flushPending = true}) {
    if (_disposed) return;
    _disposed = true;
    _filingRetry?.cancel();
    _subscriptionGeneration++;
    _syncAgain = false;

    _startupRetryTimer?.cancel();
    _startupRetryTimer = null;

    final hadPending = _publishDebounce != null;
    _publishDebounce?.cancel();
    _publishDebounce = null;

    if (flushPending && hadPending && _remoteEnabled) {
      unawaited(_publish(allowDisposed: true));
    }

    _unsubscribe?.call();
    _unsubscribe = null;
  }

  /// Files [channelId] in the new section in the same write, when given.
  void createSection(String name, {String? channelId}) {
    if (!_editable) return;
    final maxOrder = _store.sections.fold<int>(
      -1,
      (max, s) => s.order > max ? s.order : max,
    );
    final section = ChannelSection(
      id: _uuid.v4(),
      name: name.trim(),
      order: maxOrder + 1,
    );
    _store = ChannelSectionStore(
      sections: [..._store.sections, section],
      assignments: channelId == null
          ? _store.assignments
          : {..._store.assignments, channelId: section.id},
    );
    _persist();
    markDirty();
  }

  void renameSection(String sectionId, String? newName, {String? icon}) {
    if (!_editable) return;
    _store = ChannelSectionStore(
      sections: [
        for (final s in _store.sections)
          if (s.id == sectionId)
            ChannelSection(
              id: s.id,
              name: newName?.trim() ?? s.name,
              icon: icon ?? s.icon,
              order: s.order,
            )
          else
            s,
      ],
      assignments: _store.assignments,
    );
    _persist();
    markDirty();
  }

  void deleteSection(String sectionId) {
    if (!_editable) return;
    final updatedAssignments = Map<String, String>.from(_store.assignments)
      ..removeWhere((_, sid) => sid == sectionId);
    _store = ChannelSectionStore(
      sections: [
        for (final s in _store.sections)
          if (s.id != sectionId) s,
      ],
      assignments: updatedAssignments,
    );
    _persist();
    markDirty();
  }

  void moveSectionUp(String sectionId) {
    if (!_editable) return;
    final sorted = _sortedSections();
    final idx = sorted.indexWhere((s) => s.id == sectionId);
    if (idx <= 0) return;
    _swapOrders(sorted, idx, idx - 1);
    markDirty();
  }

  void moveSectionDown(String sectionId) {
    if (!_editable) return;
    final sorted = _sortedSections();
    final idx = sorted.indexWhere((s) => s.id == sectionId);
    if (idx < 0 || idx >= sorted.length - 1) return;
    _swapOrders(sorted, idx, idx + 1);
    markDirty();
  }

  void assignChannel(String channelId, String sectionId) {
    if (!_editable) return;
    final updated = Map<String, String>.from(_store.assignments)
      ..[channelId] = sectionId;
    _store = ChannelSectionStore(
      sections: _store.sections,
      assignments: updated,
    );
    _persist();
    markDirty();
  }

  void unassignChannel(String channelId) {
    if (!_editable) return;
    final updated = Map<String, String>.from(_store.assignments)
      ..remove(channelId);
    _store = ChannelSectionStore(
      sections: _store.sections,
      assignments: updated,
    );
    _persist();
    markDirty();
  }

  void markDirty() {
    if (!_remoteEnabled || _disposed) return;
    _localRevision++;
    _publishPending = true;
    _publishDebounce?.cancel();
    _publishDebounce = Timer(const Duration(seconds: 5), () {
      _publishDebounce = null;
      unawaited(
        _publish().whenComplete(
          () => _publishPending = _publishDebounce != null,
        ),
      );
    });
  }

  /// Returns whether the fetch reached the relay (regardless of whether a
  /// remote blob exists).
  Future<bool> _fetchAndMerge({
    bool allowDisposed = false,
    bool Function()? isCurrent,
  }) async {
    if (_relaySession == null) return false;
    try {
      final events = await _relaySession.fetchHistory(
        NostrFilter(
          kinds: const [EventKind.readState],
          authors: [pubkey],
          tags: const {
            '#d': ['channel-sections', workspaceCoordinate],
          },
          limit: 2,
        ),
      );
      if (_disposed && !allowDisposed) return false;
      // A pending local edit fences only the legacy head it would replace.
      _mergeEvents(events, legacy: isCurrent == null || isCurrent());
      _persist();
      if (!_disposed) _onChanged();
      return true;
    } catch (error) {
      debugPrint('[ChannelSectionsManager] fetch failed: $error');
      // Local state remains usable when relay is unavailable.
      return false;
    }
  }

  /// Returns whether the live subscription was established.
  Future<bool> _startLiveSubscription() async {
    if (_relaySession == null || _disposed) return false;
    final generation = ++_subscriptionGeneration;
    _caughtUpSinceSubscribe = false;
    try {
      final unsubscribe = await _relaySession.subscribeWithStatus(
        NostrFilter(
          kinds: const [EventKind.readState],
          authors: [pubkey],
          tags: const {
            '#d': ['channel-sections', workspaceCoordinate],
          },
          limit: 2,
        ),
        _handleIncomingEvent,
        onClosed: (message) => _handleSubscriptionClosed(generation, message),
        // Its EOSE has delivered both retained heads.
        onStatusChanged: (status) {
          if (status == RelaySubscriptionStatus.ready &&
              generation == _subscriptionGeneration) {
            _caughtUpSinceSubscribe = true;
          }
        },
        // One coordinate's newer head must not bound the other's replay.
        resumeSince: false,
      );
      if (_disposed || generation != _subscriptionGeneration) {
        unsubscribe();
        return false;
      }
      _unsubscribe = unsubscribe;
      return true;
    } catch (error) {
      debugPrint('[ChannelSectionsManager] live subscription failed: $error');
      // Non-fatal — local state and history still work; retried by the
      // startup-sync backoff.
      return false;
    }
  }

  /// A relay `CLOSED` can arrive after `subscribe()` already reported
  /// success: the 500ms readiness wait times out silently under load, and
  /// the rate-limit rejection lands later. Without this handler the manager
  /// would keep a dead subscription and never retry — the exact
  /// load-correlated cold-start failure this retry exists for.
  void _handleSubscriptionClosed(int generation, String message) {
    if (_disposed || generation != _subscriptionGeneration) return;
    debugPrint(
      '[ChannelSectionsManager] live subscription closed by relay: $message',
    );
    _unsubscribe = null;
    _subscriptionGeneration++;
    _scheduleStartupRetry();
  }

  void _mergeEvents(List<NostrEvent> events, {required bool legacy}) {
    // Cached sections can hold edits that never reached a relay holding no
    // Team record; a read that finds none confirms only an empty layout.
    if (_lastRemoteEventId == null &&
        !events.any(
          (e) => e.pubkey == pubkey && e.getTagValue('d') == 'channel-sections',
        )) {
      _confirmed = const ChannelSectionStore();
    }
    for (final event in events) {
      if (event.pubkey != pubkey) continue;
      _mergeEvent(event, legacy: legacy);
    }
    // A lock adopted before this read confirmed the baseline still drops
    // what desktop never saw.
    if (_workspace != null) _store = _confirmed;
  }

  void _mergeEvent(NostrEvent event, {bool legacy = true}) {
    // Another community's groups must never reach this community's store.
    if (!_servesThisCommunity) return;
    final dTag = event.getTagValue('d');
    if (dTag == workspaceCoordinate) return _mergeWorkspace(event);
    if (dTag != 'channel-sections' || !legacy) return;

    try {
      final plaintext = _crypto.decrypt(event.content);
      final parsed = jsonDecode(plaintext);
      if (parsed is! Map<String, dynamic>) return;

      final incoming = ChannelSectionStore.fromJson(parsed);

      if (_isAfterCursor(event.createdAt, event.id)) {
        _lastRemoteCreatedAt = event.createdAt;
        _lastRemoteEventId = event.id;
        _store = incoming;
        _confirmed = incoming;
        _persist();
        // A pending debounce stays armed: its republish re-converges an OK
        // that later wins the cursor after this head replaced the store.
      }
    } catch (_) {
      // Decryption failure or parse error — keep existing state.
    }
  }

  void _mergeWorkspace(NostrEvent event) {
    // The cursor and lock trust this head's timestamp and ID, which only a
    // checked signature vouches for.
    if (!isAuthenticReadStateEvent(event, viewer: pubkey) ||
        event.createdAt < _workspaceCreatedAt ||
        (event.createdAt == _workspaceCreatedAt &&
            event.id.compareTo(_workspaceEventId) >= 0)) {
      return;
    }
    try {
      final plaintext = _crypto.decrypt(event.content);
      _workspace = WorkspaceRecord.decode(plaintext);
      final first = _workspacePlaintext == null;
      _workspacePlaintext = plaintext;
      if (first) unawaited(_discoverFiling());
      _workspaceCreatedAt = event.createdAt;
      _workspaceEventId = event.id;
      // Desktop never saw an unpublished Team edit, so its layout omits it.
      _publishDebounce?.cancel();
      _publishDebounce = null;
      _publishPending = false;
      if (!identical(_store, _confirmed)) {
        _store = _confirmed;
        _persist();
      }
      if (!_disposed) {
        _storage.writeWorkspace(pubkey, relayUrl, (
          plaintext: plaintext,
          createdAt: event.createdAt,
          eventId: event.id,
        ));
      }
    } catch (error) {
      // Desktop rejects the same record, so keep the last readable head.
      debugPrint('[ChannelSectionsManager] unreadable workspace head: $error');
    }
  }

  /// Last-write-wins. Relay retains `ORDER BY created_at DESC, id ASC`: at
  /// equal second the lower event ID wins.
  bool _isAfterCursor(int createdAt, String id) =>
      createdAt > _lastRemoteCreatedAt ||
      (createdAt == _lastRemoteCreatedAt &&
          id.compareTo(_lastRemoteEventId ?? '') < 0);

  void _handleIncomingEvent(NostrEvent event) {
    if (_disposed) return;
    _mergeEvent(event);
    if (!_disposed) _onChanged();
  }

  bool _isIdenticalToLastPublished() {
    final last = _lastPublishedStore;
    if (last == null) return false;
    if (last.sections.length != _store.sections.length) return false;
    if (last.assignments.length != _store.assignments.length) return false;
    for (var i = 0; i < _store.sections.length; i++) {
      final a = last.sections[i];
      final b = _store.sections[i];
      if (a.id != b.id ||
          a.name != b.name ||
          a.icon != b.icon ||
          a.order != b.order) {
        return false;
      }
    }
    for (final key in _store.assignments.keys) {
      if (last.assignments[key] != _store.assignments[key]) return false;
    }
    return true;
  }

  Future<void> _publish({bool allowDisposed = false}) async {
    if ((!allowDisposed && _disposed) ||
        _workspace != null ||
        !_remoteEnabled ||
        _signedEventRelay == null ||
        !_servesThisCommunity) {
      return;
    }

    // Read-before-write: only a successful read can rule out a unified head
    // the legacy record must not follow.
    var read = await _fetchAndMerge(allowDisposed: allowDisposed);
    // A retired manager cannot schedule a retry, so its flush re-reads here.
    for (var i = 0; !read && allowDisposed && i < 2; i++) {
      read = await _fetchAndMerge(allowDisposed: true);
    }
    if (!read) {
      _retryPublishLater();
      return;
    }
    _failedPreflights = 0;

    // No-op suppression: skip if nothing changed
    if (_isIdenticalToLastPublished() ||
        !_servesThisCommunity ||
        _workspace != null) {
      return;
    }

    final submitted = _store;
    final revision = _localRevision;
    try {
      final payload = jsonEncode(submitted.toJson());
      final ciphertext = _crypto.encrypt(payload);
      final createdAt = max(currentUnixSeconds(), _lastRemoteCreatedAt + 1);

      String? signedId;
      await _signedEventRelay.submit(
        kind: EventKind.readState,
        content: ciphertext,
        tags: [
          ['d', 'channel-sections'],
          ['t', 'channel-sections'],
        ],
        createdAt: createdAt,
        onSigned: (event) => signedId = event.id,
        // A unified head can arrive during the relay's rate-limit wait.
        mayPublish: () async =>
            (allowDisposed || !_disposed) &&
            _workspace == null &&
            _servesThisCommunity,
      );

      // Keep the cursor a coherent (created_at, id) pair so an OK that beats
      // its own echo cannot make later same-second heads compare against a
      // stale ID. A newer head learned during the await stays.
      if (signedId != null && _isAfterCursor(createdAt, signedId!)) {
        _lastRemoteCreatedAt = createdAt;
        _lastRemoteEventId = signedId;
        // Only the head the relay keeps is confirmed.
        _confirmed = submitted;
        // A same-second loser merged during the await must not strand the
        // device on content the relay did not keep.
        if (revision == _localRevision && !identical(_store, submitted)) {
          _store = submitted;
          _persist();
          if (!_disposed) _onChanged();
        }
      }
      _lastPublishedStore = ChannelSectionStore(
        sections: List.of(submitted.sections),
        assignments: Map.of(submitted.assignments),
      );
    } catch (error) {
      debugPrint('[ChannelSectionsManager] publish failed: $error');
    }
  }

  /// Retries a publish whose preflight read failed, backing off to 40s.
  void _retryPublishLater() {
    if (_disposed || _publishDebounce != null) return;
    final delay = Duration(seconds: 5 << min(_failedPreflights++, 3));
    _publishPending = true;
    _publishDebounce = Timer(delay, () {
      _publishDebounce = null;
      unawaited(
        _publish().whenComplete(
          () => _publishPending = _publishDebounce != null,
        ),
      );
    });
  }

  /// Switching community rebuilds the session in place before this manager
  /// is retired, so in between it must neither take in nor publish data.
  bool get _servesThisCommunity {
    final served = _relaySession?.relayUrl;
    return served == null || served == relayUrl;
  }

  /// A retired manager never writes the prefs key its successor now owns.
  void _persist() {
    if (_disposed) return;
    _storage.write(pubkey, relayUrl, _store);
  }

  List<ChannelSection> _sortedSections() {
    final sorted = _store.sections.toList()
      ..sort((a, b) => a.order.compareTo(b.order));
    return sorted;
  }

  void _swapOrders(List<ChannelSection> sorted, int indexA, int indexB) {
    final orderA = sorted[indexA].order;
    final orderB = sorted[indexB].order;
    final idA = sorted[indexA].id;
    final idB = sorted[indexB].id;

    _store = ChannelSectionStore(
      sections: [
        for (final s in _store.sections)
          if (s.id == idA)
            ChannelSection(id: s.id, name: s.name, icon: s.icon, order: orderB)
          else if (s.id == idB)
            ChannelSection(id: s.id, name: s.name, icon: s.icon, order: orderA)
          else
            s,
      ],
      assignments: _store.assignments,
    );
    _persist();
  }
}
