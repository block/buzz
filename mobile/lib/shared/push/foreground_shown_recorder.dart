import 'dart:async';

import 'package:flutter/foundation.dart'
    show defaultTargetPlatform, visibleForTesting;
import 'package:flutter/widgets.dart' show TargetPlatform;
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../community/community_provider.dart';
import '../diagnostics/diagnostic_reporter.dart';
import '../relay/nostr_models.dart';
import '../relay/relay_provider.dart';
import '../relay/relay_session.dart';
import 'notification_body.dart';
import 'push_subscription.dart';
import 'push_wake_eligibility.dart';
import 'shown_message_store.dart';

/// Records the messages the app receives while it runs as shown, so a later
/// wake does not notify for them.
///
/// A wake does nothing while the app is in the foreground, since the running
/// app already shows new messages. Without this record, a message that arrived
/// in the foreground would be found by the next wake after the app goes to the
/// background, and notify for something the user already saw.
///
/// It records exactly what a wake would notify for: a message from someone
/// else that one of the subscriptions selects, with text to show. It claims
/// through the same [ShownMessageStore.claim] as a wake, which is atomic across
/// isolates, so a wake that runs at the same moment notifies at most once.
///
/// It never skips a message for being old. A live event can be old when a
/// reconnect replays what a lost connection missed, and the user sees that
/// too. The store itself refuses what is older than its reorder window before
/// the newest recorded message, which no wake fetches either.
class ForegroundShownRecorder {
  ForegroundShownRecorder({
    required this.communityId,
    required this.myPubkey,
    required this.subscriptions,
    required Future<ShownMessageStore> Function() openStore,
    required this.reporter,
  }) : _openStore = openStore;

  final String communityId;
  final String myPubkey;
  final List<BuzzPushSubscription> subscriptions;
  final DiagnosticReporter reporter;
  final Future<ShownMessageStore> Function() _openStore;

  /// Opened by the first claim, so an app that never records one never opens
  /// it.
  late final Future<ShownMessageStore> _store = _openStore();

  /// Event ids already handed to the store: the session delivers one event to
  /// every subscription it matches, and each would otherwise claim again.
  final _handled = <String>{};
  static const _handledMax = 512;

  /// Claims run one at a time, in the order events arrive, as a wake claims
  /// oldest first: a claim can advance the store's watermark, and a claim
  /// below its window is refused.
  Future<void> _tail = Future.value();

  /// Completes when every claim started so far has finished.
  @visibleForTesting
  Future<void> get idle => _tail;

  /// The relay session's live event observer. Returns at once.
  void observe(NostrEvent event) {
    if (event.pubkey.toLowerCase() == myPubkey.toLowerCase()) return;
    if (event.channelId == null) return;
    if (!subscriptions.any((s) => pushSubscriptionMatches(s, event))) return;
    if (!_handled.add(event.id)) return;
    if (_handled.length > _handledMax) _handled.remove(_handled.first);
    // A message with no text is never notified for, so there is nothing to
    // suppress.
    if (notificationBody(event.content).isEmpty) return;
    final createdAt = DateTime.fromMillisecondsSinceEpoch(
      event.createdAt * 1000,
      isUtc: true,
    );
    _tail = _tail.then((_) async {
      try {
        await (await _store).claim(communityId, event.id, createdAt);
      } catch (error, stackTrace) {
        reporter.reportError(
          error,
          stackTrace,
          operation: DiagnosticOperation.storedData,
        );
      }
    });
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
