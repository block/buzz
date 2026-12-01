import 'dart:io';
import 'dart:ui';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:path_provider/path_provider.dart';

import '../community/community.dart';
import '../community/community_storage.dart';
import '../hosted/builderlab_account.dart';
import '../http/app_http_client.dart';
import '../hosted/hosted_relay_auth.dart';
import '../hosted/organization_environment.dart';
import '../relay/relay_provider.dart';
import 'push_wake_resolver.dart';
import 'push_wake_runner.dart';
import 'shown_message_store.dart';

/// The channel the native wake handler runs a wake over. The handler starts
/// this engine, waits for [wakeReadyMethod], then asks for each wake with
/// [wakeMethod] and posts the notifications of the answer.
const androidPushWakeChannel = MethodChannel('buzz/push_wake');
const wakeReadyMethod = 'ready';
const wakeMethod = 'wake';

/// The time the native handler has left for a wake's lookup, which it sends
/// as `remainingMillis`, or null when it sends none.
Duration? wakeRemaining(Object? arguments) {
  final millis = arguments is Map ? arguments['remainingMillis'] : null;
  return millis is int ? Duration(milliseconds: millis < 0 ? 0 : millis) : null;
}

/// What a wake sends the native handler.
///
/// The handler may ask for another wake while one runs. [PushWakeRunner] folds
/// it into the run in progress, so only the call that started the run gets
/// the notifications, once. A call that joined it gets [joinedWake], which
/// tells the handler to post nothing for it.
const joinedWake = <String, Object?>{'joined': true};

Map<String, Object?> pushWakeChannelPayload(PushWakeResult result) => {
  'notifications': [
    for (final notification in result.notifications)
      {
        'eventId': notification.eventId,
        'createdAtMillis': notification.createdAt.millisecondsSinceEpoch,
        'title': notification.title,
        'body': notification.body,
        'conversationId': notification.conversationId,
        'conversationTitle': ?notification.conversationTitle,
        'category': notification.category.name,
        'target': notification.target.toMap(),
      },
  ],
  'incomplete': result.incomplete,
  'unreported': result.unreported,
};

/// The longest the handler waits to read the communities again before it
/// posts a wake's notifications.
const wakeRevalidationGrace = Duration(milliseconds: 500);

/// Answers the native handler's wake requests from a [PushWakeRunner].
///
/// The runner reads the communities when a pass starts, and a run can last
/// seconds, so the account may sign out, leave a community or turn push off
/// meanwhile. Before the notifications are handed over to be posted, they are
/// checked against the communities as they are now, and any whose community,
/// account, relay or push setting changed is dropped.
class PushWakeChannelHandler {
  PushWakeChannelHandler(
    this._runner, {
    required Future<List<Community>> Function() loadCommunities,
    this.revalidationGrace = wakeRevalidationGrace,
  }) : _loadCommunities = loadCommunities;

  final PushWakeRunner _runner;
  final Future<List<Community>> Function() _loadCommunities;
  final Duration revalidationGrace;
  Future<PushWakeResult>? _latest;

  /// Runs a wake, or joins the one in progress, within [remaining] when the
  /// handler sends it.
  Future<Map<String, Object?>> wake({Duration? remaining}) {
    final run = _runner.wake(remaining: remaining);
    // The runner hands every caller of one run the same future.
    if (identical(run, _latest)) return run.then((_) => joinedWake);
    _latest = run;
    return run.then(_stillWanted).then(pushWakeChannelPayload);
  }

  /// [result] without the notifications whose community changed since they
  /// were read. Those messages are already recorded as shown, and dropping
  /// them is the point: the user no longer wants them. Failed communities
  /// that are gone or no longer read by a wake are dropped too, so they don't
  /// raise the generic notification.
  ///
  /// When the communities can't be read in time nothing can be checked, so no
  /// preview is posted unchecked. The messages are already recorded as shown,
  /// so the result reports them as [PushWakeResult.unreported], and the
  /// handler keeps its generic notification until the user clears it. With no
  /// previews nothing was dropped, so the result goes back unchanged.
  Future<PushWakeResult> _stillWanted(PushWakeResult result) async {
    if (result.notifications.isEmpty && result.failedCommunityIds.isEmpty) {
      return result;
    }
    final List<Community> communities;
    try {
      communities = await _loadCommunities().timeout(revalidationGrace);
    } on Object catch (error) {
      debugPrint('Push wake could not read communities to recheck: $error');
      if (result.notifications.isEmpty) return result;
      return PushWakeResult(
        notifications: const [],
        failedCommunityIds: result.failedCommunityIds,
        interrupted: result.interrupted,
        unreported: true,
      );
    }
    final current = {
      for (final community in communities)
        if (pushWakeCommunityEligible(community)) community.id: community,
    };
    bool unchanged(PushWakeNotification notification) {
      final community = current[notification.target.communityId];
      return community != null &&
          community.relayUrl == notification.relayUrl &&
          pushWakeAccountPubkey(community) == notification.accountPubkey;
    }

    return PushWakeResult(
      notifications: [...result.notifications.where(unchanged)],
      failedCommunityIds: [
        ...result.failedCommunityIds.where(current.containsKey),
      ],
      // These carry no community, so they stay whichever communities remain.
      interrupted: result.interrupted,
      unreported: result.unreported,
    );
  }
}

/// Entry point of the background engine the native wake handler starts.
///
/// It runs headless: no UI and no Riverpod state. The foreground app never
/// runs this, since the handler does nothing while the app is in the
/// foreground.
Future<void> runAndroidPushWake() async {
  WidgetsFlutterBinding.ensureInitialized();
  DartPluginRegistrant.ensureInitialized();
  // Each wake runs in a new engine, and a Cronet engine opened in it would
  // outlive it.
  useDartIoHttpOnly();
  final store = await _openShownMessageStore();
  final relayHeaders = _headlessRelayHeaders();
  final communityStorage = CommunityStorage();
  final handler = PushWakeChannelHandler(
    PushWakeRunner(
      (budget) => resolvePushWake(
        store: store,
        loadCommunities: communityStorage.loadAll,
        relayHeaders: relayHeaders,
        timeouts: PushWakeTimeouts(total: budget),
      ),
    ),
    loadCommunities: communityStorage.loadAll,
  );
  androidPushWakeChannel.setMethodCallHandler(
    (call) => switch (call.method) {
      wakeMethod => handler.wake(remaining: wakeRemaining(call.arguments)),
      _ => throw MissingPluginException('Unknown ${call.method}'),
    },
  );
  await androidPushWakeChannel.invokeMethod<void>(wakeReadyMethod);
}

Future<ShownMessageStore> _openShownMessageStore() async {
  final support = await getApplicationSupportDirectory();
  return DirectoryShownMessageStore(
    Directory('${support.path}/shown_messages'),
  );
}

/// Headers for the relays that require the account's federated identity
/// (NIP-FI), read the way the foreground app reads them. The wake is a
/// background caller: it mints its own assertion, never records a failure for
/// the foreground to show, and sends none when it can't get one, so the relay
/// decides.
Future<Map<String, String>> Function(Community) _headlessRelayHeaders() {
  final organizationOrigin = OrganizationEnvironment.origin;
  // The foreground app owns these session records; a wake only reads them.
  final auth = HostedRelayAuth(
    BuilderlabAccountClient(readOnlySession: true),
    organization: organizationOrigin == null
        ? null
        : BuilderlabAccountClient(
            accountOrigin: organizationOrigin,
            readOnlySession: true,
          ),
  );
  return (community) => auth.headers(
    RelayConfig(baseUrl: community.relayUrl, nsec: community.nsec),
    background: true,
  );
}
