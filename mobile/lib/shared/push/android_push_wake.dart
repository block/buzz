import 'dart:async';
import 'dart:io';
import 'dart:ui';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../community/community.dart';
import '../hosted/builderlab_account.dart';
import '../http/app_http_client.dart';
import '../hosted/hosted_relay_auth.dart';
import '../hosted/organization_environment.dart';
import '../relay/media_disk_cache.dart' show resolveMediaCacheRoot;
import '../relay/relay_provider.dart';
import 'android_push_authority.dart';
import 'push_lease_revocation_outbox.dart' show canonicalBuzzPushRelayOrigin;
import 'push_avatar_cache.dart';
import 'push_wake_avatars.dart';
import 'push_wake_resolver.dart';
import 'push_wake_runner.dart';
import 'shown_message_store.dart';

/// The channel the native wake handler runs a wake over. The handler starts
/// this engine, waits for [wakeReadyMethod], then asks for each wake with
/// [wakeMethod] and posts the notifications of the answer.
const androidPushWakeChannel = MethodChannel('buzz/push_wake');
const wakeReadyMethod = 'ready';
const wakeMethod = 'wake';

/// The call Dart makes to the native handler to turn an avatar's image bytes
/// into a bounded circular PNG, or null when they don't decode.
const avatarThumbnailMethod = 'thumbnail';

/// The call Dart makes to the native handler once it has finished fetching the
/// avatars a wake's result said were pending (`avatarsPending`, with the same
/// id), so the handler can end the run.
const avatarsCachedMethod = 'avatarsCached';

/// The longest the avatars a wake found uncached are fetched for, after its
/// notifications are posted. Always inside what is left of the native budget.
const pushAvatarCacheBudget = Duration(seconds: 2);

/// Fetches avatars into the cache within [budget], stopping early on [cancel].
typedef PushAvatarCacher =
    Future<void> Function(
      List<PushAvatarFetch> fetches, {
      required Duration budget,
      required Future<void> cancel,
    });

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

/// Each sender's avatar is sent once, in `avatars`, and each of their
/// notifications names it by `avatarKey`, so the handler decodes it once.
Map<String, Object?> pushWakeChannelPayload(PushWakeResult result) {
  final avatars = <String, Uint8List>{};
  String? avatarKey(PushWakeNotification notification) {
    final avatar = notification.avatar;
    final sender = notification.sender;
    if (avatar == null || sender == null) return null;
    // Each community has its own cache, so its own key.
    final key = '${notification.target.communityId}:$sender';
    avatars[key] = avatar;
    return key;
  }

  final notifications = [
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
        'avatarKey': ?avatarKey(notification),
      },
  ];
  return {
    'notifications': notifications,
    if (avatars.isNotEmpty) 'avatars': avatars,
    'incomplete': result.incomplete,
    'unreported': result.unreported,
  };
}

/// Answers the native handler's wake requests from a [PushWakeRunner].
///
/// When a run's notifications had senders whose avatars weren't cached, its
/// answer says `avatarsPending` (with an id), and [cacheAvatars] then fetches
/// them, within [pushAvatarCacheBudget] and what is left of the run's budget.
/// [avatarsCached] tells the handler, with that id, when it is done. A new wake
/// stops it first, so it never competes with a lookup.
class PushWakeChannelHandler {
  PushWakeChannelHandler(
    this._runner, {
    PushAvatarCacher? cacheAvatars,
    Future<void> Function(int id)? avatarsCached,
  }) : _cacheAvatars = cacheAvatars,
       _avatarsCached = avatarsCached;

  final PushWakeRunner _runner;
  final PushAvatarCacher? _cacheAvatars;
  final Future<void> Function(int id)? _avatarsCached;
  Future<PushWakeResult>? _latest;
  Completer<void>? _stopCaching;
  var _cachingId = 0;

  /// Runs a wake, or joins the one in progress, within [remaining] when the
  /// handler sends it.
  Future<Map<String, Object?>> wake({Duration? remaining}) {
    final stop = _stopCaching;
    if (stop != null && !stop.isCompleted) stop.complete();
    final started = Stopwatch()..start();
    final run = _runner.wake(remaining: remaining);
    // The runner hands every caller of one run the same future.
    if (identical(run, _latest)) return run.then((_) => joinedWake);
    _latest = run;
    return run.then((result) {
      final payload = pushWakeChannelPayload(result);
      final cache = _cacheAvatars;
      if (cache == null || result.avatarFetches.isEmpty) return payload;
      final left =
          (remaining != null && remaining < _runner.budget
              ? remaining
              : _runner.budget) -
          started.elapsed;
      if (left <= Duration.zero) return payload;
      final id = ++_cachingId;
      final stop = _stopCaching = Completer<void>();
      payload['avatarsPending'] = id;
      unawaited(
        cache(
              result.avatarFetches,
              budget: left < pushAvatarCacheBudget
                  ? left
                  : pushAvatarCacheBudget,
              cancel: stop.future,
            )
            .catchError((Object error) {
              debugPrint(
                '[PushWake] avatar fetch failed: ${error.runtimeType}',
              );
            })
            .whenComplete(() => _avatarsCached?.call(id)),
      );
      return payload;
    });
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
  final store = await openShownMessageStore();
  final relayHeaders = _headlessRelayHeaders();
  final avatars = _nativeAvatars();
  final handler = PushWakeChannelHandler(
    PushWakeRunner(
      (budget) => resolvePushWake(
        store: store,
        relayHeaders: relayHeaders,
        relayMetadataKey: _enrolledRelayMetadataKey(),
        avatars: avatars,
        timeouts: PushWakeTimeouts(total: budget),
      ),
    ),
    cacheAvatars: (fetches, {required budget, required cancel}) async {
      // Avatars come from many hosts, so they get their own media pool.
      final client = newAppHttpClient(HttpTraffic.media);
      try {
        await cachePushAvatars(
          fetches: fetches,
          avatars: avatars,
          client: client,
          budget: budget,
          cancel: cancel,
        );
      } finally {
        client.close();
      }
    },
    avatarsCached: (id) =>
        androidPushWakeChannel.invokeMethod<void>(avatarsCachedMethod, id),
  );
  androidPushWakeChannel.setMethodCallHandler(
    (call) => switch (call.method) {
      wakeMethod => handler.wake(remaining: wakeRemaining(call.arguments)),
      _ => throw MissingPluginException('Unknown ${call.method}'),
    },
  );
  await androidPushWakeChannel.invokeMethod<void>(wakeReadyMethod);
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

/// The key each community's relay signs its channel metadata with, as the
/// foreground app learned it when it last enrolled for that relay. Null for a
/// relay it hasn't enrolled for, or one that advertised none, so the wake
/// shows no relay-signed channel titles for it. A build with no push gateway
/// never enrolls, so it knows none.
///
/// The stored state is read once per wake, on the first lookup, and every
/// community's key comes from that one read.
Future<String?> Function(Community) _enrolledRelayMetadataKey() {
  if (!Env.pushGatewayConfigured) return (_) async => null;
  final store = SecureAndroidPushStateStore.readOnly();
  final gatewayUrl = Uri.parse(Env.pushGatewayUrl);
  Future<Map<String, String>>? keys;
  return (community) async {
    final String origin;
    try {
      origin = canonicalBuzzPushRelayOrigin(community.relayUrl);
    } on FormatException {
      // A relay URL with no origin never had a grant.
      return null;
    }
    keys ??= readAndroidPushRelayMetadataKeys(store, gatewayUrl: gatewayUrl);
    return (await keys!)[origin];
  };
}

/// Avatars for the wake: thumbnails are made by the native handler, and kept
/// under the community's directory in the app's caches, which removing the
/// community deletes (see `MediaDiskCache.removeOrphans`).
PushWakeAvatars _nativeAvatars() {
  Future<Directory?>? root;
  return PushWakeAvatars(
    cacheDirectory: (community) async {
      final signer =
          (pubkeyFromNsec(community.nsec?.trim()) ?? community.pubkey)
              ?.toLowerCase();
      if (signer == null) return null;
      final caches = await (root ??= resolveMediaCacheRoot());
      if (caches == null) return null;
      return PushAvatarCache.directoryFor(caches, community.id, signer);
    },
    thumbnail: (image) => androidPushWakeChannel.invokeMethod<Uint8List>(
      avatarThumbnailMethod,
      image,
    ),
  );
}
