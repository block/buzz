import 'dart:async';

import 'package:flutter/foundation.dart'
    show defaultTargetPlatform, visibleForTesting;
import 'package:flutter/widgets.dart' show TargetPlatform;
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../community/community_provider.dart';
import '../diagnostics/diagnostic_reporter.dart';
import '../relay/nostr_models.dart';
import '../relay/app_lifecycle_provider.dart';
import '../relay/relay_provider.dart';
import '../relay/relay_session.dart';
import 'push_subscription.dart';
import 'push_wake_eligibility.dart';
import 'shown_message_store.dart';

/// Records the messages the app receives while it is in the foreground as
/// shown, so a later wake does not notify for them.
///
/// A wake does nothing while the app is in the foreground, since the running
/// app already shows new messages. Without this record, a message that arrived
/// in the foreground would be found by the next wake after the app goes to the
/// background, and notify for something the user already saw.
///
/// It records what a wake would claim: a message from someone else that one of
/// the subscriptions selects. A wake claims a message with no text too, then
/// skips it. It records through [ShownMessageStore.recordShown], which shares
/// the claim marker a wake creates, so a wake that runs at the same moment
/// notifies at most once, and which leaves the wake's fetch window alone:
/// receiving one message live says nothing about the ones before it.
///
/// It records nothing once the app leaves the foreground, although the
/// connection outlives that for a grace period and for background work such
/// as a notification reply. A message that arrives then is not on screen, and
/// a wake must notify for it.
///
/// It never skips a message for being old. A live event can be old when a
/// reconnect replays what a lost connection missed, and the user sees that
/// too.
class ForegroundShownRecorder {
  ForegroundShownRecorder({
    required this.communityId,
    required this.myPubkey,
    required this.subscriptions,
    required bool Function() isForeground,
    required Future<ShownMessageStore> Function() openStore,
    required this.reporter,
  }) : _isForeground = isForeground,
       _openStore = openStore;

  final String communityId;
  final String myPubkey;
  final List<BuzzPushSubscription> subscriptions;
  final DiagnosticReporter reporter;
  final bool Function() _isForeground;
  final Future<ShownMessageStore> Function() _openStore;

  /// Opened by the first record, so an app that never records one never opens
  /// it. An open that fails is tried again by the next message.
  ShownMessageStore? _store;
  Future<ShownMessageStore>? _opening;

  /// Only the first failure is reported: storage that fails usually fails for
  /// every message.
  bool _reported = false;

  /// Event ids already handed to the store: the session delivers one event to
  /// every subscription it matches, and each would otherwise record again.
  final _handled = <String>{};
  static const _handledMax = 512;

  final _pending = <Future<void>>{};

  /// The relay session does not check live event ids, and the store rejects
  /// one that is not an event id. Skipped here, so a malformed event does not
  /// use up the one report a real storage failure needs.
  static final _eventId = RegExp(r'^[0-9a-f]{64}$');

  /// Completes when every record started so far has finished.
  @visibleForTesting
  Future<void> get idle => Future.wait(_pending.toList());

  /// The relay session's live event observer. Returns at once.
  void observe(NostrEvent event) {
    if (!_isForeground()) return;
    if (event.pubkey.toLowerCase() == myPubkey.toLowerCase()) return;
    if (event.channelId == null) return;
    if (!subscriptions.any((s) => pushSubscriptionMatches(s, event))) return;
    final id = event.id;
    if (!_eventId.hasMatch(id)) return;
    if (!_handled.add(id)) return;
    if (_handled.length > _handledMax) _handled.remove(_handled.first);
    final createdAt = DateTime.fromMillisecondsSinceEpoch(
      event.createdAt * 1000,
      isUtc: true,
    );
    late final Future<void> recording;
    recording = _record(
      id,
      createdAt,
    ).whenComplete(() => _pending.remove(recording));
    _pending.add(recording);
  }

  Future<void> _record(String id, DateTime createdAt) async {
    final opening = _store == null ? _opening ??= _openStore() : null;
    try {
      final store = _store ??= await opening!;
      await store.recordShown(communityId, id, createdAt);
    } catch (error, stackTrace) {
      if (identical(_opening, opening)) _opening = null;
      // A later delivery of the same message tries again.
      _handled.remove(id);
      if (_reported) return;
      _reported = true;
      reporter.reportError(
        error,
        stackTrace,
        operation: DiagnosticOperation.storedData,
      );
    }
  }
}

/// How the app opens the record it shares with background wakes. Tests
/// replace it.
final shownMessageStoreOpenerProvider =
    Provider<Future<ShownMessageStore> Function()>(
      (ref) => openShownMessageStore,
    );

/// Keeps a [ForegroundShownRecorder] observing the active community's relay
/// session while push is on for it. Android only: iOS notifies from its own
/// extension and has no wake that reads this record.
final foregroundShownRecorderProvider = Provider.autoDispose<void>((ref) {
  if (!Env.pushGatewayConfigured ||
      defaultTargetPlatform != TargetPlatform.android) {
    return;
  }
  final community = ref.watch(activeCommunityProvider).value;
  final myPubkey = ref.watch(myPubkeyProvider);
  if (community == null ||
      myPubkey == null ||
      !community.pushNotificationsEnabled) {
    return;
  }
  final subscriptions = community.pushSubscriptionState.authoritative;
  if (subscriptions.isEmpty) return;
  final recorder = ForegroundShownRecorder(
    communityId: community.id,
    myPubkey: myPubkey,
    subscriptions: subscriptions,
    // Read at each delivery: the provider outlives the foreground by turns.
    isForeground: () => ref.read(appForegroundProvider),
    openStore: ref.watch(shownMessageStoreOpenerProvider),
    reporter: SignerDiagnosticReporter(
      ref.read(diagnosticReporterProvider),
      signer: myPubkey,
    ),
  );
  ref.onDispose(
    ref
        .read(relaySessionProvider.notifier)
        .addLiveEventObserver(recorder.observe),
  );
});
