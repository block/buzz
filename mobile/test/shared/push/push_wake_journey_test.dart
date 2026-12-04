import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/push/foreground_shown_recorder.dart';
import 'package:buzz/shared/push/push_avatar_cache.dart';
import 'package:buzz/shared/push/push_wake_avatars.dart';
import 'package:buzz/shared/push/push_wake_resolver.dart';
import 'package:buzz/shared/push/shown_message_store.dart';

import 'package:buzz/shared/push/push_wake_runner.dart';
import 'package:crypto/crypto.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/relay/nostr_models.dart';
import 'package:buzz/shared/utils/string_utils.dart';
import 'package:nostr/nostr.dart' as nostr;

import '../../helpers/push_wake_fixture.dart';

// Payload and pagination assertions allow for a busy test runner.
// The deadline scenarios below supply their own short budgets.
const _contentTimeouts = PushWakeTimeouts(
  request: Duration(seconds: 15),
  metadata: Duration(seconds: 10),
  total: Duration(seconds: 30),
);

void main() {
  late Directory directory;
  late PushWakeFixture fixture;

  setUp(() {
    directory = Directory.systemTemp.createTempSync('push-wake-');
    fixture = PushWakeFixture(directory);
  });
  tearDown(() => directory.deleteSync(recursive: true));

  // The message fetches a relay saw, without the name lookups after them.
  Iterable<List<Map<String, dynamic>>> messageQueries(FakePushRelay relay) =>
      relay.queries.where((query) => query.first.containsKey('since'));

  // Records a message as shown [age] ago, as an earlier wake would have.
  Future<void> shownAgo(FakePushRelay relay, Duration age) async {
    expect(
      await fixture.openStore().claim(
        relay.communityId,
        age.inSeconds.toRadixString(16).padLeft(64, '0'),
        pushWakeClock.subtract(age),
      ),
      isTrue,
    );
  }

  group('a message the app received in the foreground', () {
    ForegroundShownRecorder appRecorder(FakePushRelay relay) =>
        ForegroundShownRecorder(
          communityId: relay.communityId,
          myPubkey: relay.me.pubkey,
          subscriptions: relay.community.pushSubscriptionState.authoritative,
          isForeground: () => true,
          openStore: () async => fixture.openStore(),
          reporter: const NoopDiagnosticReporter(),
        );

    test('does not notify on the first wake, which still looks back one '
        'reorder window from now', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      relay.message(dm, friend, 'history', age: const Duration(minutes: 25));
      final seen = relay.message(
        dm,
        friend,
        'seen in the app',
        age: const Duration(minutes: 14),
      );
      final missed = relay.message(dm, friend, 'arrived with the app closed');

      final recording = appRecorder(relay)..observe(seen);
      await recording.idle;
      final result = await fixture.wake();

      expect(result.notifications.map((n) => n.eventId), [missed.id]);
    });

    test('past the bound on its records still does not notify, and a '
        'message it never received still does', () async {
      const kept = DirectoryShownMessageStore.maxRecorded;
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      // Received in the app over days during which no wake ran.
      final store = fixture.openStore();
      for (var n = 0; n < kept + 600; n++) {
        await store.recordShown(
          relay.communityId,
          n.toRadixString(16).padLeft(64, '0'),
          pushWakeClock.subtract(Duration(minutes: 30 + n)),
        );
      }
      final seen = relay.message(
        dm,
        friend,
        'seen in the app',
        age: const Duration(minutes: 1),
      );
      final missed = relay.message(dm, friend, 'arrived with the app closed');

      final recording = appRecorder(relay)..observe(seen);
      await recording.idle;
      final claims = [
        for (final entry in directory.listSync(recursive: true))
          if (entry is File && entry.uri.pathSegments.last.startsWith('c-'))
            entry,
      ];
      expect(
        claims.length,
        lessThanOrEqualTo(kept + DirectoryShownMessageStore.maxPrunedPerWake),
      );
      final result = await fixture.wake();

      expect(result.notifications.map((n) => n.eventId), [missed.id]);
    });

    test('does not hide an older one it never received', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      // The last wake was two hours ago.
      final old = relay.message(
        dm,
        friend,
        'old',
        age: const Duration(hours: 2),
      );
      expect(
        await fixture.openStore().claim(
          relay.communityId,
          old.id,
          DateTime.fromMillisecondsSinceEpoch(
            old.createdAt * 1000,
            isUtc: true,
          ),
        ),
        isTrue,
      );
      final missed = relay.message(
        dm,
        friend,
        'sent while the phone was offline',
        age: const Duration(minutes: 50),
      );
      final seen = relay.message(
        dm,
        friend,
        'seen in the app',
        age: const Duration(minutes: 1),
      );

      final recording = appRecorder(relay)..observe(seen);
      await recording.idle;
      final result = await fixture.wake();

      expect(result.notifications.map((n) => n.eventId), [missed.id]);
      // The wake fetched both, so the next one starts after them.
      expect((await fixture.wake()).notifications, isEmpty);
    });

    // Records [count] DMs as received in the app, one every [spacing] and
    // ending now, after a wake two hours ago.
    Future<List<NostrEvent>> receivedInApp(
      FakePushRelay relay,
      int count,
      Duration spacing,
    ) async {
      await shownAgo(relay, const Duration(hours: 2));
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      final received = [
        for (var i = count - 1; i >= 0; i--)
          relay.message(
            dm,
            friend,
            'seen in the app',
            at: pushWakeClock.subtract(spacing * i),
          ),
      ];
      final recording = appRecorder(relay);
      received.forEach(recording.observe);
      await recording.idle;
      return received;
    }

    test('more than one fetch can read moves the next fetch past them, '
        'with one generic notification', () async {
      final relay = fixture.addCommunity();
      final received = await receivedInApp(
        relay,
        260,
        const Duration(seconds: 15),
      );

      final first = await fixture.wake();
      expect(first.incomplete, isTrue);
      expect(first.notifications, isEmpty);

      final before = messageQueries(relay).length;
      final second = await fixture.wake();
      expect(second.incomplete, isFalse);
      expect(second.notifications, isEmpty);
      expect(messageQueries(relay).length - before, lessThanOrEqualTo(2));
      expect(
        (await fixture.openStore().newestShown(relay.communityId))?.at,
        DateTime.fromMillisecondsSinceEpoch(
          received.last.createdAt * 1000,
          isUtc: true,
        ),
      );
    });

    test('a fetch that reads them all moves the next fetch past them and '
        'prunes the old records', () async {
      final relay = fixture.addCommunity();
      await receivedInApp(relay, 60, const Duration(minutes: 1));

      final first = await fixture.wake();
      expect(first.incomplete, isFalse);
      expect(first.notifications, isEmpty);

      final before = messageQueries(relay).length;
      expect((await fixture.wake()).notifications, isEmpty);
      expect(messageQueries(relay).length - before, 1);

      final cutoff =
          pushWakeClock.millisecondsSinceEpoch ~/ 1000 -
          shownMessageReorderWindow.inSeconds;
      final markers = [
        for (final entry in directory.listSync(recursive: true))
          if (entry is File) entry.uri.pathSegments.last,
      ];
      expect(markers, isNotEmpty);
      for (final marker in markers) {
        expect(
          int.parse(marker.split('-')[1]),
          greaterThanOrEqualTo(cutoff),
          reason: marker,
        );
      }
    });
  });

  for (final upgraded in [false, true]) {
    test('a future-dated DM fetched again does not hide an older one'
        '${upgraded ? ', after the first claim in the layout before watermarks '
                  'had their own directory' : ''}', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      // Sent from a phone whose clock runs 12 minutes fast.
      final stamp = pushWakeClock.add(const Duration(minutes: 12));
      final ahead = relay.message(dm, friend, 'from the future', at: stamp);
      final later = pushWakeClock.add(const Duration(minutes: 6));

      if (upgraded) {
        // As the release before claimed it: a claim marker at the stamp and a
        // watermark beside it, capped at the claim time.
        String name(String kind, DateTime time) =>
            '$kind-${(time.millisecondsSinceEpoch ~/ 1000).toString().padLeft(12, '0')}-${ahead.id}';
        final community = Directory(
          '${directory.path}/${sha256.convert(relay.communityId.codeUnits)}',
        )..createSync(recursive: true);
        File('${community.path}/${name('c', stamp)}').createSync();
        File('${community.path}/${name('w', pushWakeClock)}').createSync();
      } else {
        expect((await fixture.wake()).notifications.map((n) => n.eventId), [
          ahead.id,
        ]);
      }
      expect((await fixture.wake(at: later)).notifications, isEmpty);
      // Inside the first wake's window, but committed after the second read
      // it, or on a page that read failed.
      final unseen = relay.message(
        dm,
        friend,
        'arrived late',
        at: pushWakeClock.subtract(const Duration(minutes: 10)),
      );

      final result = await fixture.wake(at: later);
      expect(result.notifications.map((n) => n.eventId), [unseen.id]);
      expect((await fixture.wake(at: later)).notifications, isEmpty);
    });
  }

  test('a DM and a mention notify, and nothing else does', () async {
    final relay = fixture.addCommunity();
    final dm = relay.dmChannel();
    final muted = relay.dmChannel();
    final room = relay.channel();
    final friend = relay.person('Friend');
    final bystander = relay.person('Bystander');
    relay.mute(muted);

    final direct = relay.message(dm, friend, 'hello **there**');
    final mention = relay.message(
      room,
      friend,
      'look at this',
      mention: relay.me,
    );
    // Not notifying: my own message from another device, a muted DM, a
    // hellthread tagging more people than the limit, chatter that doesn't
    // mention me, and a message with no text.
    relay.message(dm, relay.me, 'sent from my laptop');
    relay.message(muted, friend, 'muted');
    relay.message(
      room,
      friend,
      'everyone!',
      mention: relay.me,
      extraMentions: List.generate(20, (_) => nostr.Keys.generate().public),
    );
    relay.message(room, bystander, 'unrelated');
    relay.message(dm, friend, '`` ``');

    final result = await fixture.wake();

    expect(result.incomplete, isFalse);
    expect(result.notifications.map((n) => n.eventId), [mention.id, direct.id]);

    // Messages are read from the writer, so one that just arrived is not
    // missed to a lagging replica. Names can come from any replica.
    for (final filter in relay.queries.expand((query) => query)) {
      expect(
        filter['consistency'],
        filter.containsKey('since') ? 'strong' : isNull,
        reason: '$filter',
      );
    }
    final [first, second] = result.notifications;
    expect(first.category, PushWakeCategory.mention);
    expect(first.title, 'Friend');
    expect(first.body, 'look at this');
    expect(first.conversationTitle, '#${room.name}');
    expect(first.target.channelId, room.id);
    expect(first.target.eventId, mention.id);
    expect(second.category, PushWakeCategory.directMessage);
    expect(second.body, 'hello there');
    expect(second.conversationTitle, isNull);
    expect(second.conversationId, isNot(first.conversationId));

    // Tapping a reply opens the thread of the message it answers, as in the
    // inbox: a reply to a reply opens its direct parent's thread, and a
    // broadcast reply is a top-level message with no thread.
    List<List<String>> replyTo(NostrEvent root, [NostrEvent? parent]) => [
      ['e', root.id, '', 'root'],
      ['e', (parent ?? root).id, '', 'reply'],
    ];
    final start = relay.message(dm, friend, 'thread start');
    final reply = relay.message(
      dm,
      friend,
      'first reply',
      extraTags: replyTo(start),
    );
    final nested = relay.message(
      dm,
      friend,
      'reply to the reply',
      extraTags: replyTo(start, reply),
    );
    final broadcast = relay.message(
      dm,
      friend,
      'also for the channel',
      extraTags: [
        ...replyTo(start, reply),
        ['broadcast', '1'],
      ],
    );
    expect(
      {
        for (final n in (await fixture.wake()).notifications)
          n.eventId: n.target.threadRootId,
      },
      {
        start.id: null,
        reply.id: start.id,
        nested.id: reply.id,
        broadcast.id: null,
      },
    );

    // Names come from signed events only. A profile or channel name that
    // fails verification leaves the short key and no channel name, and the
    // message still shows.
    final stranger = relay.person('Impostor', forged: true);
    final lookalike = relay.channel(forged: true);
    final forged = relay.message(
      lookalike,
      stranger,
      'trust me',
      mention: relay.me,
    );
    final unnamed = (await fixture.wake()).notifications.single;
    expect(unnamed.eventId, forged.id);
    expect(unnamed.title, shortPubkey(stranger.pubkey));
    expect(unnamed.conversationTitle, isNull);
  });

  test('a channel title is taken only from the relay key', () async {
    final relay = fixture.addCommunity();
    final friend = relay.person('Friend');
    final real = relay.channel();
    // Validly signed, but by a key that is not the relay's.
    final lookalike = relay.channel(signedBy: nostr.Keys.generate());
    // A relay that ignores the `authors` it was asked for still can't pass
    // another key's channel name off as its own.
    relay.ignoresAuthors = true;
    final fromReal = relay.message(real, friend, 'one', mention: relay.me);
    final fromLookalike = relay.message(
      lookalike,
      friend,
      'two',
      mention: relay.me,
    );

    final result = await fixture.wake();
    final titles = {
      for (final n in result.notifications) n.eventId: n.conversationTitle,
    };
    expect(titles, {fromReal.id: '#${real.name}', fromLookalike.id: isNull});
    final lookup = relay.queries
        .expand((filters) => filters)
        .singleWhere((filter) => (filter['kinds'] as List).contains(39000));
    expect(lookup['authors'], [relay.relayKey.public]);
  });

  test('without a known relay key, channel titles are not looked up', () async {
    final relay = fixture.addCommunity();
    final friend = relay.person('Friend');
    final channel = relay.channel();
    final message = relay.message(channel, friend, 'one', mention: relay.me);

    final result = await fixture.wake(relayMetadataKey: (_) async => null);

    final notification = result.notifications.single;
    expect(notification.eventId, message.id);
    expect(notification.conversationTitle, isNull);
    // The sender's name is still looked up and still verified.
    expect(notification.title, 'Friend');
    expect(
      relay.queries.expand((filters) => filters),
      everyElement(
        predicate<Map<String, dynamic>>(
          (filter) => !(filter['kinds'] as List).contains(39000),
        ),
      ),
    );
  });

  test('a relay key that fails to read costs no sender name', () async {
    final relay = fixture.addCommunity();
    final friend = relay.person('Friend');
    final message = relay.message(relay.dmChannel(), friend, 'hi');

    final result = await fixture.wake(
      relayMetadataKey: (_) async => throw const FormatException('corrupt'),
    );

    final notification = result.notifications.single;
    expect(notification.eventId, message.id);
    expect(notification.title, 'Friend');
    expect(result.incomplete, isFalse);
  });

  group('sender avatars', () {
    Uint8List bytes(String text) => Uint8List.fromList(utf8.encode(text));
    String? avatarOf(PushWakeResult result, String title) {
      final avatar = result.notifications
          .singleWhere((n) => n.title == title)
          .avatar;
      return avatar == null ? null : utf8.decode(avatar);
    }

    int filesEnding(FakePushRelay relay, String suffix) {
      final directory = fixture.avatarDirectory(relay.community);
      return directory.existsSync()
          ? directory.listSync().where((f) => f.path.endsWith(suffix)).length
          : 0;
    }

    int cacheFiles(FakePushRelay relay) => filesEnding(relay, '.png');
    int misses(FakePushRelay relay) => filesEnding(relay, '.miss');

    /// Lets late work (a released download or thumbnail) run to its end.
    Future<void> drain() async {
      await pumpEventQueue();
      await Future.wait(fixture.thumbnails);
      await pumpEventQueue();
    }

    Future<void> untilMediaRequests(FakePushRelay relay, int count) async {
      while (relay.mediaRequests.length < count) {
        await pumpEventQueue(times: 1);
      }
    }

    const assertion = {'Nostr-Federated-Identity': 'Bearer assertion'};
    final hash = 'ab' * 32;

    test('a picture is fetched after its notification, and shows on the '
        'sender\'s next one', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      // The relay lacks the WebP thumbnail, so the JPEG one is taken, and both
      // reads carry the media signature and the relay's own headers.
      relay.media['/media/$hash.thumb.jpg'] = bytes('jpeg-thumb');
      final friend = relay.person(
        'Friend',
        picture: 'https://${relay.host}/media/$hash.png',
      );
      relay.message(dm, friend, 'one');

      // The first notification shows the letter: nothing was cached, and the
      // wake itself never asks for the picture.
      var result = await fixture.wake(relayHeaders: assertion);
      expect(avatarOf(result, 'Friend'), isNull);
      expect(relay.mediaRequests, isEmpty);
      expect(result.avatarFetches, hasLength(1));

      await fixture.cacheAvatars(result);
      expect(relay.mediaRequests.map((r) => r.url.path), [
        '/media/$hash.thumb.webp',
        '/media/$hash.thumb.jpg',
      ]);
      for (final request in relay.mediaRequests) {
        expect(request.headers['Authorization'], startsWith('Nostr '));
        expect(request.headers['Nostr-Federated-Identity'], 'Bearer assertion');
        // A redirect would carry the credentials to another host.
        expect(request.followRedirects, isFalse);
      }

      // The next notification from the same sender shows it with no request,
      // until the saved thumbnail is a week old.
      relay.message(dm, friend, 'two');
      result = await fixture.wake(relayHeaders: assertion);
      expect(avatarOf(result, 'Friend'), 'thumb:jpeg-thumb');
      expect(result.avatarFetches, isEmpty);
      expect(fixture.thumbnailed, hasLength(1));
      final old = DateTime.now().subtract(const Duration(days: 8));
      for (final file in fixture.avatarDirectory(relay.community).listSync()) {
        (file as File).setLastModifiedSync(old);
      }
      relay.message(dm, friend, 'three');
      result = await fixture.wake(relayHeaders: assertion);
      expect(avatarOf(result, 'Friend'), isNull);
      await fixture.cacheAvatars(result);
      expect(relay.mediaRequests, hasLength(4));
      expect(cacheFiles(relay), 1);
    });

    test('an invite-joined community reads its relay\'s thumbnails', () async {
      // Invites store the relay's wss:// URL; its media is on the https one.
      final relay = fixture.addCommunity()..relayScheme = 'wss';
      relay.media['/media/$hash.thumb.webp'] = bytes('webp-thumb');
      relay.message(
        relay.dmChannel(),
        relay.person(
          'Friend',
          picture: 'https://${relay.host}/media/$hash.png',
        ),
        'hi',
      );

      await fixture.cacheAvatars(await fixture.wake(relayHeaders: assertion));

      final request = relay.mediaRequests.single;
      expect(request.url.path, '/media/$hash.thumb.webp');
      expect(request.headers['Authorization'], startsWith('Nostr '));
      expect(request.headers['Nostr-Federated-Identity'], 'Bearer assertion');
      expect(cacheFiles(relay), 1);
    });

    test('relay credentials go only to the relay\'s own origin', () async {
      final relay = fixture.addCommunity();
      final web = fixture.web;
      // A picture anywhere else is fetched with no credentials, and a relay
      // URL on another scheme, host or port is anywhere else. An animated
      // picture's fragment is dropped. Inline images need no request.
      web.images['/a.webp'] = bytes('web-image');
      web.images['/media/$hash.png'] = bytes('web-media');
      relay.media['/media/$hash.png'] = bytes('relay-original');
      final pictures = {
        'Web': 'https://${web.host}/a.webp#still',
        'WebMedia': 'https://${web.host}/media/$hash.png',
        'Plain': 'http://${relay.host}/media/$hash.png',
        'OtherPort': 'https://${relay.host}:80/media/$hash.png',
        'Inline': 'data:image/png;base64,${base64.encode(bytes('inline'))}',
      };
      for (final MapEntry(:key, :value) in pictures.entries) {
        relay.message(
          relay.dmChannel(),
          relay.person(key, picture: value),
          key,
        );
      }

      await fixture.cacheAvatars(await fixture.wake(relayHeaders: assertion));
      for (final MapEntry(:key, :value) in pictures.entries) {
        relay.message(
          relay.dmChannel(),
          relay.person(key, picture: value),
          key,
        );
      }
      // The second message from each sender is a different person here, with
      // the same picture, so it is served from the cache.
      final result = await fixture.wake(relayHeaders: assertion);

      expect(
        {for (final key in pictures.keys) key: avatarOf(result, key)},
        {
          'Web': 'thumb:web-image',
          'WebMedia': 'thumb:web-media',
          'Plain': 'thumb:relay-original',
          'OtherPort': 'thumb:relay-original',
          'Inline': 'thumb:inline',
        },
      );
      expect(web.requests, hasLength(2));
      expect(web.requests.first.url.hasFragment, isFalse);
      expect(relay.mediaRequests, hasLength(2));
      for (final request in [...web.requests, ...relay.mediaRequests]) {
        expect(request.headers, isNot(contains('Authorization')));
        expect(request.headers, isNot(contains('Nostr-Federated-Identity')));
      }
    });

    test(
      'pictures that can\'t be fetched or decoded leave the letter',
      () async {
        final relay = fixture.addCommunity();
        final web = fixture.web;
        // No request is made for a source that isn't an http(s) URL or a PNG,
        // JPEG or WebP data image.
        web.images['/bad.png'] = bytes('bad-image');
        web.images['/huge.png'] = Uint8List(pushAvatarMaxDownloadBytes + 1);
        final skipped = {
          'Script': 'javascript:alert(1)',
          'Ftp': 'ftp://${web.host}/a.webp',
          'UserInfo': 'https://user:pw@${web.host}/a.webp',
          'Svg': 'data:image/svg+xml;base64,${base64.encode(bytes('<svg/>'))}',
          'NotBase64': 'data:image/png;base64,%%%',
          'TooLong': 'https://${web.host}/${'a' * 3000}',
          'Missing': 'https://${web.host}/missing.png',
          'Undecodable': 'https://${web.host}/bad.png',
          'Huge': 'https://${web.host}/huge.png',
          'Broken': 'https://${relay.host}/media/${'cd' * 32}.png',
        };
        relay.mediaStatus = 500;
        for (final MapEntry(:key, :value) in skipped.entries) {
          relay.message(
            relay.dmChannel(),
            relay.person(key, picture: value),
            key,
          );
        }

        final first = await fixture.wake(relayHeaders: assertion);
        // A wake looks up at most eight senders' pictures.
        expect(
          first.avatarFetches.length,
          lessThanOrEqualTo(pushWakeMaxAvatars),
        );
        await fixture.cacheAvatars(first);

        expect(
          {for (final key in skipped.keys) key: avatarOf(first, key)},
          {for (final key in skipped.keys) key: isNull},
        );
        expect(
          web.requests.map((r) => r.url.path),
          everyElement(isIn(['/missing.png', '/bad.png', '/huge.png'])),
        );
        expect(cacheFiles(relay), 0);

        // Each failure is remembered for a while, so the next wakes don't
        // ask for those pictures again.
        expect(misses(relay), first.avatarFetches.length);
        final failed = {for (final f in first.avatarFetches) f.cacheKey};
        for (final MapEntry(:key, :value) in skipped.entries) {
          relay.message(
            relay.dmChannel(),
            relay.person(key, picture: value),
            key,
          );
        }
        final second = await fixture.wake(relayHeaders: assertion);
        expect(
          second.avatarFetches.where((f) => failed.contains(f.cacheKey)),
          isEmpty,
        );
      },
    );

    test('a stalled picture host never holds the wake up', () async {
      final relay = fixture.addCommunity();
      // Every picture host stalls until the end of the test.
      final stalled = relay.mediaHold = Completer<void>();
      relay.message(
        relay.dmChannel(),
        relay.person(
          'Friend',
          picture: 'https://${relay.host}/media/${'ef' * 32}.png',
        ),
        'hi',
      );

      // The wake answers while the host is still stalled, having asked it for
      // nothing, so the host can't push the answer past the native generic
      // notification or take a joined wake's pass.
      final result = await fixture.wake(relayHeaders: assertion);
      expect(stalled.isCompleted, isFalse);
      expect(result.notifications.single.title, 'Friend');
      expect(relay.mediaRequests, isEmpty);
      expect(fixture.web.requests, isEmpty);
      stalled.complete();
    });

    test('slow storage costs the avatars, never the names', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final picture = 'data:image/png;base64,${base64.encode(bytes('png'))}';
      final friend = relay.person('Friend', picture: picture);
      await PushAvatarCache(
        fixture.avatarDirectory(relay.community),
      ).write(picture, bytes('thumb:png'));
      relay.message(dm, friend, 'one');

      // The cache can't be read before the wake's budget ends, so the
      // notification goes out named, with the letter, and the community
      // counts as read.
      final held = fixture.cacheHold = Completer<void>();
      final result = await fixture.wake(
        timeouts: const PushWakeTimeouts(total: Duration(seconds: 1)),
      );
      expect(result.notifications.single.title, 'Friend');
      expect(avatarOf(result, 'Friend'), isNull);
      expect(result.failedCommunityIds, isEmpty);
      expect(result.avatarFetches, isEmpty);
      held.complete();
      fixture.cacheHold = null;

      // Read in time, the same cache gives the next notification its avatar.
      relay.message(dm, friend, 'two');
      expect(avatarOf(await fixture.wake(), 'Friend'), 'thumb:png');
    });

    test('a slow picture is dropped when it arrives too late, and is not asked '
        'for again for a while', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final slowHash = 'ef' * 32;
      relay.media['/media/$slowHash.thumb.webp'] = bytes('late');
      final slow = relay.person(
        'Slow',
        picture: 'https://${relay.host}/media/$slowHash.png',
      );
      relay.message(dm, slow, 'slow');
      final result = await fixture.wake(relayHeaders: assertion);
      expect(avatarOf(result, 'Slow'), isNull);

      // Fetching it afterwards ends with its budget, and nothing is decoded
      // or saved when the picture does arrive.
      final held = relay.mediaHold = Completer<void>();
      await fixture.cacheAvatars(
        result,
        budget: const Duration(milliseconds: 100),
      );
      held.complete();
      await drain();
      expect(fixture.thumbnailed, isEmpty);
      expect(cacheFiles(relay), 0);
      // It counts as a miss, so the sender's next wakes don't ask again.
      expect(misses(relay), 1);
      relay.message(dm, slow, 'again');
      expect(
        (await fixture.wake(relayHeaders: assertion)).avatarFetches,
        isEmpty,
      );

      // The same when the picture arrives in time and the decoder is slow.
      relay.mediaHold = null;
      final decoding = fixture.thumbnailHold = Completer<void>();
      await fixture.cacheAvatars(
        result,
        budget: const Duration(milliseconds: 100),
      );
      decoding.complete();
      await drain();
      expect(cacheFiles(relay), 0);
      fixture.thumbnailHold = null;

      // A new wake stops a fetch still running, and that is no miss: the
      // picture may well be quick next time.
      for (final file in fixture.avatarDirectory(relay.community).listSync()) {
        file.deleteSync();
      }
      final stalled = relay.mediaHold = Completer<void>();
      final cancel = Completer<void>();
      final requests = relay.mediaRequests.length;
      final fetching = fixture.cacheAvatars(result, cancel: cancel.future);
      await untilMediaRequests(relay, requests + 1);
      cancel.complete();
      await fetching;
      stalled.complete();
      await drain();
      expect(cacheFiles(relay), 0);
      expect(misses(relay), 0);
    });

    test('a picture is fetched once, and only for notifications that are '
        'shown', () async {
      // Eight senders share one picture: one request, one decode.
      final busy = fixture.addCommunity();
      busy.media['/media/$hash.thumb.webp'] = bytes('shared');
      for (var i = 0; i < 20; i++) {
        busy.message(
          busy.dmChannel(),
          busy.person(
            'Busy$i',
            picture: 'https://${busy.host}/media/$hash.png',
          ),
          'new $i',
        );
      }
      // An older message in another community falls past the cap of 20, so
      // its sender's picture would show nowhere and is not fetched.
      final quiet = fixture.addCommunity();
      quiet.message(
        quiet.dmChannel(),
        quiet.person('Quiet', picture: 'https://${fixture.web.host}/quiet.png'),
        'old',
        age: const Duration(minutes: 8),
      );

      final result = await fixture.wake(relayHeaders: assertion);
      expect(
        result.notifications.map((n) => n.title),
        isNot(contains('Quiet')),
      );
      expect(
        result.avatarFetches.map((f) => f.community.id),
        everyElement(busy.communityId),
      );
      await fixture.cacheAvatars(result);
      expect(busy.mediaRequests, hasLength(1));
      expect(fixture.web.requests, isEmpty);
      expect(fixture.thumbnailed, hasLength(1));
    });

    test(
      'a community removed while its picture downloads gets no cache back',
      () async {
        final relay = fixture.addCommunity();
        relay.media['/media/$hash.thumb.webp'] = bytes('thumb');
        relay.message(
          relay.dmChannel(),
          relay.person(
            'Friend',
            picture: 'https://${relay.host}/media/$hash.png',
          ),
          'hi',
        );
        final result = await fixture.wake(relayHeaders: assertion);
        final held = relay.mediaHold = Completer<void>();
        var stored = [relay.community];
        final fetching = fixture.cacheAvatars(
          result,
          loadCommunities: () async => stored,
        );
        await untilMediaRequests(relay, 1);

        // Removal updates the stored list first, then sweeps its caches.
        stored = [];
        final communityDirectory = fixture
            .avatarDirectory(relay.community)
            .parent
            .parent;
        if (communityDirectory.existsSync()) {
          communityDirectory.deleteSync(recursive: true);
        }
        held.complete();
        await fetching;

        expect(fixture.avatarDirectory(relay.community).existsSync(), isFalse);
        expect(communityDirectory.existsSync(), isFalse);
      },
    );
  });

  test('a direct message does not wait for the relay key', () async {
    final relay = fixture.addCommunity();
    final friend = relay.person('Friend');
    final message = relay.message(relay.dmChannel(), friend, 'hi');

    final result = await fixture.wake(
      relayMetadataKey: (_) => Completer<String?>().future,
    );

    final notification = result.notifications.single;
    expect(notification.eventId, message.id);
    expect(notification.title, 'Friend');
    expect(result.incomplete, isFalse);
  });

  test('the names step does not wait for the relay key', () async {
    final relay = fixture.addCommunity();
    final friend = relay.person('Friend');
    final mention = relay.message(
      relay.channel(),
      friend,
      'hi',
      mention: relay.me,
    );
    final dm = relay.message(relay.dmChannel(), friend, 'hello');

    final watch = Stopwatch()..start();
    final result = await fixture.wake(
      relayMetadataKey: (_) => Completer<String?>().future,
      timeouts: const PushWakeTimeouts(
        metadata: Duration(seconds: 3),
        total: Duration(seconds: 5),
      ),
    );

    expect(watch.elapsed, lessThan(const Duration(seconds: 2)));
    final byId = {for (final n in result.notifications) n.eventId: n};
    expect(byId.keys, unorderedEquals([mention.id, dm.id]));
    expect(byId[mention.id]!.title, 'Friend');
    expect(byId[dm.id]!.title, 'Friend');
    expect(byId[mention.id]!.conversationTitle, isNull);
    expect(result.incomplete, isFalse);
  });

  test(
    'a pending relay key leaves a short names budget to the profiles',
    () async {
      final relay = fixture.addCommunity();
      final friend = relay.person('Friend');
      final mention = relay.message(
        relay.channel(),
        friend,
        'hi',
        mention: relay.me,
      );
      final dm = relay.message(relay.dmChannel(), friend, 'hello');

      final result = await fixture.wake(
        relayMetadataKey: (_) => Completer<String?>().future,
        timeouts: const PushWakeTimeouts(metadata: Duration(milliseconds: 100)),
      );

      final profileQueries = relay.queries.where(
        (filters) => filters.any(
          (filter) => (filter['kinds'] as List).contains(EventKind.profile),
        ),
      );
      expect(profileQueries, hasLength(1));
      final byId = {for (final n in result.notifications) n.eventId: n};
      expect(byId.keys, unorderedEquals([mention.id, dm.id]));
      expect(byId[mention.id]!.title, 'Friend');
      expect(byId[dm.id]!.title, 'Friend');
      expect(result.incomplete, isFalse);
    },
  );

  test('shown messages stay shown, and a missed wake is recovered', () async {
    final relay = fixture.addCommunity();
    final first = relay.dmChannel();
    final second = relay.dmChannel();
    final friend = relay.person('Friend');
    // History from before this install knew about the community.
    relay.message(first, friend, 'ancient', age: const Duration(hours: 2));
    final arrived = relay.message(first, friend, 'one');

    expect((await fixture.wake()).notifications.map((n) => n.eventId), [
      arrived.id,
    ]);
    expect((await fixture.wake()).notifications, isEmpty);

    // Several messages arrive across two conversations while no wake does.
    final b = relay.message(second, friend, 'two');
    final c = relay.message(first, friend, 'three');
    final d = relay.message(second, friend, 'four');
    final recovered = await fixture.wake();
    expect(recovered.notifications.map((n) => n.eventId), [d.id, c.id, b.id]);
    expect(
      recovered.notifications.map((n) => n.conversationId).toSet(),
      hasLength(2),
    );
    expect((await fixture.wake()).notifications, isEmpty);

    // Later wakes fetch from the last shown message, not from the start.
    final since = relay.queries.last.first['since'] as int;
    expect(
      since,
      greaterThan(
        pushWakeClock
                .subtract(const Duration(hours: 1))
                .millisecondsSinceEpoch ~/
            1000,
      ),
    );

    // A message stamped earlier than one already shown (clock skew or
    // delivery order) still notifies, once.
    final older = relay.message(
      first,
      friend,
      'five',
      age: const Duration(minutes: 10),
    );
    expect(older.createdAt, lessThan(d.createdAt));
    expect((await fixture.wake()).notifications.map((n) => n.eventId), [
      older.id,
    ]);
    expect((await fixture.wake()).notifications, isEmpty);

    // After a long quiet spell, every message since the last shown one
    // notifies, however far apart they arrived.
    final quiet = fixture.addCommunity();
    await shownAgo(quiet, const Duration(hours: 2));
    final quietDm = quiet.dmChannel();
    final quietFriend = quiet.person('Friend');
    final earlier = quiet.message(
      quietDm,
      quietFriend,
      'while you were away',
      age: const Duration(minutes: 50),
    );
    final latest = quiet.message(quietDm, quietFriend, 'and now');
    final caughtUp = await fixture.wake();
    expect(caughtUp.incomplete, isFalse);
    expect(
      caughtUp.notifications
          .where((n) => n.target.communityId == quiet.communityId)
          .map((n) => n.eventId),
      [latest.id, earlier.id],
    );

    // Messages that can't notify can fill a page of the fetch, and an
    // eligible one behind them must still show: here a DM behind messages
    // already shown, and a mention behind mentions in a muted channel.
    final crowded = fixture.addCommunity();
    final crowdedDm = crowded.dmChannel();
    final mutedDm = crowded.dmChannel();
    final crowdedRoom = crowded.channel();
    crowded.mute(mutedDm);
    final chatty = crowded.person('Chatty');
    const buriedAge = Duration(minutes: 12);
    final buriedDm = crowded.message(
      crowdedDm,
      chatty,
      'buried',
      age: buriedAge,
    );
    final buriedMention = crowded.message(
      crowdedRoom,
      chatty,
      'buried mention',
      mention: crowded.me,
      age: buriedAge,
    );
    for (var i = 0; i < pushWakeMessagePageSize + 5; i++) {
      final seen = crowded.message(crowdedDm, chatty, 'seen $i');
      expect(
        await fixture.openStore().claim(
          crowded.communityId,
          seen.id,
          DateTime.fromMillisecondsSinceEpoch(
            seen.createdAt * 1000,
            isUtc: true,
          ),
        ),
        isTrue,
      );
      crowded.message(mutedDm, chatty, 'muted $i', mention: crowded.me);
    }
    final dug = await fixture.wake();
    expect(dug.incomplete, isFalse);
    expect(
      dug.notifications
          .where((n) => n.target.communityId == crowded.communityId)
          .map((n) => n.eventId),
      unorderedEquals([buriedDm.id, buriedMention.id]),
    );
    expect(crowded.queries.first.every((f) => f['until'] == null), isTrue);
    expect(crowded.queries[1].every((f) => f['until'] != null), isTrue);
    expect((await fixture.wake()).notifications, isEmpty);

    // Subscriptions overlap: a DM that mentions me answers the DM filter and
    // also matches the mention filter. Being older than the room's mentions,
    // it must not move the mention filter's next page past them.
    final overlap = fixture.addCommunity();
    final palDm = overlap.dmChannel();
    final noisyDm = overlap.dmChannel();
    final room = overlap.channel();
    overlap.mute(noisyDm);
    final pal = overlap.person('Pal');
    final expected = [
      overlap
          .message(
            palDm,
            pal,
            'dm mention',
            mention: overlap.me,
            age: const Duration(minutes: 13),
          )
          .id,
      for (final minutes in [12, 11, 10])
        overlap
            .message(
              room,
              pal,
              'mention $minutes',
              mention: overlap.me,
              age: Duration(minutes: minutes),
            )
            .id,
    ];
    for (var i = 0; i < pushWakeMessagePageSize + 5; i++) {
      overlap.message(noisyDm, pal, 'muted $i', mention: overlap.me);
    }
    final untangled = await fixture.wake(timeouts: _contentTimeouts);
    expect(untangled.incomplete, isFalse);
    expect(
      untangled.notifications
          .where((n) => n.target.communityId == overlap.communityId)
          .map((n) => n.eventId),
      unorderedEquals(expected),
    );
  });

  test('every community notifies, each from its own relay', () async {
    final relays = [fixture.addCommunity(), fixture.addCommunity()];
    final events = <String>[];
    for (final relay in relays) {
      final dm = relay.dmChannel();
      events.add(relay.message(dm, relay.person('Friend'), 'hi').id);
    }

    final result = await fixture.wake();

    expect(result.notifications.map((n) => n.eventId).toSet(), events.toSet());
    expect(
      result.notifications.map((n) => n.target.communityId).toSet(),
      relays.map((r) => r.communityId).toSet(),
    );

    // Storage fails midway through one community. The other community's
    // message and the one claimed before the failure still show, and the
    // failing community is reported so the next wake finishes it, even
    // when the message left over arrived long after the one claimed.
    final [healthy, _] = relays;
    // A community whose last shown message is old, so the one left over is
    // also far from the one claimed.
    final failing = fixture.addCommunity();
    final newer = healthy.message(
      healthy.dmChannel(),
      healthy.person('A'),
      'a',
    );
    await shownAgo(failing, const Duration(hours: 2));
    final failingDm = failing.dmChannel();
    final friend = failing.person('B');
    final claimed = failing.message(
      failingDm,
      friend,
      'older',
      age: const Duration(minutes: 40),
    );
    final skipped = failing.message(failingDm, friend, 'newer');
    final partial = await fixture.wake(
      store: FailingShownMessageStore(
        fixture.openStore(),
        failing.communityId,
        succeed: 1,
      ),
    );
    expect(partial.notifications.map((n) => n.eventId).toSet(), {
      newer.id,
      claimed.id,
    });
    expect(partial.failedCommunityIds, [failing.communityId]);
    expect((await fixture.wake()).notifications.map((n) => n.eventId), [
      skipped.id,
    ]);
  });

  test(
    'a burst is bounded per conversation and overall, and not repeated',
    () async {
      final relay = fixture.addCommunity();
      final friend = relay.person('Friend');
      final channels = List.generate(4, (_) => relay.dmChannel());
      for (final channel in channels) {
        for (var i = 0; i < 12; i++) {
          relay.message(channel, friend, 'message $i');
        }
      }

      final result = await fixture.wake();

      expect(result.notifications, hasLength(pushWakeMaxNotifications));
      final counts = <String, int>{};
      for (final n in result.notifications) {
        counts.update(n.conversationId, (c) => c + 1, ifAbsent: () => 1);
      }
      expect(
        counts.values.every((c) => c <= pushWakeMaxPerConversation),
        isTrue,
      );
      // The messages left out are recorded as shown, so they don't resurface.
      expect((await fixture.wake()).notifications, isEmpty);
    },
  );

  group('slow and unreachable relays', () {
    const timeouts = PushWakeTimeouts(
      request: Duration(milliseconds: 150),
      metadata: Duration(milliseconds: 100),
      total: Duration(milliseconds: 600),
    );

    test('return what they have inside the budget, and recover', () async {
      final slow = fixture.addCommunity();
      final healthy = fixture.addCommunity();
      final dead = fixture.addCommunity();
      final slowMessage = slow.message(
        slow.dmChannel(),
        slow.person('Friend'),
        'slow',
      );
      final healthyMessage = healthy.message(
        healthy.dmChannel(),
        healthy.person('Friend'),
        'fast',
      );
      slow.silent = true;
      dead.unreachable = true;

      final watch = Stopwatch()..start();
      final result = await fixture.wake(timeouts: timeouts);

      expect(watch.elapsed, lessThan(const Duration(seconds: 2)));
      expect(result.notifications.map((n) => n.eventId), [healthyMessage.id]);
      expect(result.incomplete, isTrue);
      expect(
        result.failedCommunityIds,
        [dead.communityId, slow.communityId]..sort(),
      );

      // Nothing was recorded for the communities that failed, so the next
      // wake finds their messages once they answer.
      slow.silent = false;
      dead.unreachable = false;
      final next = await fixture.wake(timeouts: timeouts);
      expect(next.incomplete, isFalse);
      expect(next.notifications.map((n) => n.eventId), [slowMessage.id]);

      // A relay that answers with more than a wake will buffer, inflate or
      // verify costs only its own community, and its messages are still
      // there once it behaves.
      final hostile = fixture.addCommunity();
      final hostileMessage = hostile.message(
        hostile.dmChannel(),
        hostile.person('Friend'),
        'hostile',
      );
      final signed = jsonEncode(hostileMessage.toJson());
      final hostileAnswers = <String, http.Response Function()>{
        // Tiny on the wire, huge once inflated.
        'a gzip bomb': () => http.Response.bytes(
          gzip.encode(utf8.encode('[${' ' * (pushWakeMaxResponseBytes + 1)}]')),
          200,
          headers: {'content-type': 'application/json'},
        ),
        'an oversized body': () => http.Response(
          '[${' ' * (pushWakeMaxResponseBytes + 1)}]',
          200,
          headers: {'content-type': 'application/json'},
        ),
        'more events than asked for': () => http.Response(
          '[${List.filled(1000, signed).join(',')}]',
          200,
          headers: {'content-type': 'application/json'},
        ),
      };
      for (final MapEntry(:key, :value) in hostileAnswers.entries) {
        hostile.hostileResponse = value;
        final attempt = await fixture.wake(timeouts: _contentTimeouts);
        expect(attempt.failedCommunityIds, [hostile.communityId], reason: key);
        expect(attempt.notifications, isEmpty, reason: key);
      }
      hostile.hostileResponse = null;
      final recovered = await fixture.wake(timeouts: _contentTimeouts);
      expect(recovered.notifications.map((n) => n.eventId), [
        hostileMessage.id,
      ]);

      // A page too big to take is asked for again with half the events, and
      // the fetch carries on at that size.
      final heavy = fixture.addCommunity();
      final heavyDm = heavy.dmChannel();
      heavy.mute(heavyDm);
      final bulky = heavy.person('Friend');
      final small = heavy.message(
        heavy.channel(),
        bulky,
        'small',
        mention: heavy.me,
        age: const Duration(minutes: 12),
      );
      final bulk = 'x' * 90000;
      for (var i = 0; i < 60; i++) {
        heavy.message(heavyDm, bulky, bulk, mention: heavy.me);
      }
      final halved = await fixture.wake();
      expect(halved.incomplete, isFalse);
      expect(halved.notifications.map((n) => n.eventId), [small.id]);
      expect(
        [for (final query in messageQueries(heavy)) query.first['limit']],
        [pushWakeMessagePageSize, 25, 25, 25],
      );

      // A relay with more history than the page cap allows still shows the
      // newest messages, and leaves its community unfinished.
      final endless = fixture.addCommunity();
      final endlessDm = endless.dmChannel();
      endless.mute(endlessDm);
      final noisy = endless.person('Friend');
      for (
        var i = 0;
        i < pushWakeMessagePageSize * pushWakeMaxMessagePages;
        i++
      ) {
        endless.message(endlessDm, noisy, 'noise $i', mention: endless.me);
      }
      final newest = endless.message(
        endless.channel(),
        noisy,
        'newest',
        mention: endless.me,
      );
      final capped = await fixture.wake();
      expect(capped.failedCommunityIds, [endless.communityId]);
      expect(
        capped.notifications
            .where((n) => n.target.communityId == endless.communityId)
            .map((n) => n.eventId),
        [newest.id],
      );
      expect(messageQueries(endless), hasLength(pushWakeMaxMessagePages));

      // A later page failing leaves the community unfinished too, and the
      // next wake reads on from what was shown.
      final flaky = fixture.addCommunity();
      final flakyDm = flaky.dmChannel();
      flaky.mute(flakyDm);
      final flakyFriend = flaky.person('Friend');
      final older = flaky.message(
        flaky.channel(),
        flakyFriend,
        'older',
        mention: flaky.me,
        age: const Duration(minutes: 12),
      );
      for (var i = 0; i < pushWakeMessagePageSize + 5; i++) {
        flaky.message(flakyDm, flakyFriend, 'noise $i', mention: flaky.me);
      }
      final latest = flaky.message(
        flaky.channel(),
        flakyFriend,
        'latest',
        mention: flaky.me,
      );
      flaky.unreachableAfter = 1;
      final cut = await fixture.wake();
      expect(cut.failedCommunityIds, contains(flaky.communityId));
      expect(
        cut.notifications
            .where((n) => n.target.communityId == flaky.communityId)
            .map((n) => n.eventId),
        [latest.id],
      );
      flaky.unreachableAfter = null;
      final resumed = await fixture.wake();
      expect(
        resumed.notifications
            .where((n) => n.target.communityId == flaky.communityId)
            .map((n) => n.eventId),
        [older.id],
      );

      // A full page inside one second can't be paged by time: the next
      // request would answer the same page. The fetch stops there, leaving
      // the community unfinished, rather than spending its pages on repeats.
      final stuck = fixture.addCommunity();
      final stuckDm = stuck.dmChannel();
      stuck.mute(stuckDm);
      final stuckFriend = stuck.person('Friend');
      stuck.message(
        stuck.channel(),
        stuckFriend,
        'behind',
        mention: stuck.me,
        age: const Duration(minutes: 12),
      );
      final second = pushWakeClock.subtract(const Duration(minutes: 1));
      for (var i = 0; i < pushWakeMessagePageSize + 5; i++) {
        stuck.message(
          stuckDm,
          stuckFriend,
          'same second $i',
          mention: stuck.me,
          at: second,
        );
      }
      final repeated = await fixture.wake();
      expect(repeated.failedCommunityIds, contains(stuck.communityId));
      expect(messageQueries(stuck), hasLength(2));
    });

    test('with nothing found say so, so the caller can fall back', () async {
      final relay = fixture.addCommunity()..unreachable = true;
      relay.message(relay.dmChannel(), relay.person('Friend'), 'hi');

      final result = await fixture.wake(timeouts: timeouts);

      expect(result.notifications, isEmpty);
      expect(result.incomplete, isTrue);

      // The budget starts with the wake, so a community list that never
      // loads can't hold it past that either.
      final unloaded = await fixture
          .wake(
            timeouts: timeouts,
            loadCommunities: () => Completer<List<Community>>().future,
          )
          .timeout(const Duration(seconds: 2));
      expect(unloaded.notifications, isEmpty);
      expect(unloaded.interrupted, isTrue);

      // The runner passes that on, so the caller still falls back.
      final run = await PushWakeRunner(
        (budget) => fixture.wake(
          timeouts: PushWakeTimeouts(total: budget),
          loadCommunities: () => Completer<List<Community>>().future,
        ),
      ).wake(remaining: Duration.zero).timeout(const Duration(seconds: 2));
      expect(run.notifications, isEmpty);
      expect(run.incomplete, isTrue);
    });

    test('the whole wake stops at its total budget, claims included', () async {
      final relay = fixture.addCommunity()..silent = true;
      final first = relay
          .message(relay.dmChannel(), relay.person('Friend'), 'hi')
          .id;
      const patient = PushWakeTimeouts(
        request: Duration(seconds: 30),
        total: Duration(milliseconds: 300),
      );

      final watch = Stopwatch()..start();
      final result = await fixture.wake(timeouts: patient);

      expect(watch.elapsed, lessThan(const Duration(seconds: 2)));
      expect(result.failedCommunityIds, [relay.communityId]);

      // Storage that stalls on one claim past the budget doesn't hold the
      // wake. Messages not yet claimed stay unclaimed for the next wake. A
      // claim that only wins after the wake answered is recorded as shown but
      // never returned, so its community is reported incomplete, the wake is
      // marked unreported, and the caller falls back.
      relay.silent = false;
      final friend = relay.person('Friend');
      final sent = [
        first,
        for (var i = 0; i < 3; i++)
          for (final channel in [relay.dmChannel()])
            for (var j = 0; j < 6; j++)
              relay.message(channel, friend, 'message $i $j').id,
      ];
      const tight = PushWakeTimeouts(
        request: Duration(seconds: 30),
        metadata: Duration(seconds: 30),
        total: Duration(milliseconds: 700),
      );
      // The oldest is claimed first, so the resolver always reaches it
      // before the deadline, however slow the runner.
      final heldId = sent.first;
      final release = Completer<void>();
      final heldStore = HeldClaimShownMessageStore(
        fixture.openStore(),
        heldId,
        release.future,
      );
      final stopped = Stopwatch()..start();
      final partial = await fixture.wake(store: heldStore, timeouts: tight);
      expect(stopped.elapsed, lessThan(const Duration(seconds: 2)));
      expect(heldStore.entered, isTrue);
      release.complete();
      expect(await heldStore.recorded, isTrue);
      final partialIds = partial.notifications.map((n) => n.eventId).toList();
      expect(partialIds, isNot(contains(heldId)));
      expect(partial.failedCommunityIds, [relay.communityId]);
      expect(partial.unreported, isTrue);
      final rest = await fixture.wake();
      expect(rest.incomplete, isFalse);
      expect(
        [...partialIds, ...rest.notifications.map((n) => n.eventId)]..sort(),
        [...sent.where((id) => id != heldId)]..sort(),
      );

      relay.slowProfiles = true;
      final late = relay.message(relay.dmChannel(), friend, 'late names');
      final lookup = Stopwatch()..start();
      final unnamed = await fixture.wake(timeouts: tight);
      expect(lookup.elapsed, lessThan(const Duration(seconds: 2)));
      expect(unnamed.notifications.map((n) => n.eventId), [late.id]);
      // Cut short outside any claim, everything it claimed is returned.
      expect(unnamed.unreported, isFalse);

      // Storage that never answers for one community holds back neither the
      // others nor what it claimed before it stalled, and the community is
      // left for the next wake.
      final healthy = fixture.addCommunity();
      final stalled = fixture.addCommunity();
      final healthyFriend = healthy.person('Friend');
      final stalledFriend = stalled.person('Friend');
      final healthyDm = healthy.dmChannel();
      final stalledDm = stalled.dmChannel();
      final fine = healthy.message(healthyDm, healthyFriend, 'fine');
      final claimedFirst = stalled.message(stalledDm, stalledFriend, 'first');
      stalled.message(stalledDm, stalledFriend, 'second');
      final hung = Stopwatch()..start();
      final cutShort = await fixture
          .wake(
            store: StalledShownMessageStore(
              fixture.openStore(),
              stalled.communityId,
              succeed: 1,
            ),
            timeouts: tight,
          )
          .timeout(const Duration(seconds: 3));
      expect(hung.elapsed, lessThan(const Duration(seconds: 2)));
      expect(cutShort.failedCommunityIds, [stalled.communityId]);
      expect(cutShort.notifications.map((n) => n.eventId).toSet(), {
        fine.id,
        claimedFirst.id,
      });
      // The claim still running may yet win, recording a message the wake
      // never returned, so the wake says so.
      expect(cutShort.unreported, isTrue);

      // A stalled claim for a message with nothing to show would not have
      // been returned anyway, so nothing is lost.
      final blank = fixture.addCommunity();
      blank.message(blank.dmChannel(), blank.person('Friend'), '  \n\t ');
      final blankStall = await fixture
          .wake(
            store: StalledShownMessageStore(
              fixture.openStore(),
              blank.communityId,
              succeed: 0,
            ),
            timeouts: tight,
          )
          .timeout(const Duration(seconds: 3));
      expect(blankStall.failedCommunityIds, [blank.communityId]);
      expect(blankStall.unreported, isFalse);

      // Once the budget is spent, nothing more is sent to a relay.
      final gate = Completer<void>();
      int queried() => fixture.relays.fold(0, (n, r) => n + r.queries.length);
      final before = queried();
      final gated = await fixture.wake(
        store: SlowShownMessageStore(
          fixture.openStore(),
          Duration.zero,
          newestGate: gate.future,
        ),
        timeouts: const PushWakeTimeouts(total: Duration(milliseconds: 300)),
      );
      expect(gated.notifications, isEmpty);
      gate.complete();
      await Future<void>.delayed(const Duration(milliseconds: 100));
      expect(queried(), before);
    });
  });

  group('overlapping writers', () {
    Future<void> untilQueries(FakePushRelay relay, int count) async {
      while (relay.queries.length < count) {
        await Future<void>.delayed(Duration.zero);
      }
    }

    test('two wakes in different isolates never notify twice', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      final sent = [
        for (var i = 0; i < 5; i++) relay.message(dm, friend, 'message $i').id,
      ];
      final release = relay.hold = Completer<void>();

      // Each opens its own store over the same files.
      final wakes = [
        fixture.wake(store: fixture.openStore()),
        fixture.wake(store: fixture.openStore()),
      ];
      await untilQueries(relay, 2);
      release.complete();
      final results = await Future.wait(wakes);

      final shown = [
        for (final result in results)
          ...result.notifications.map((n) => n.eventId),
      ];
      expect(shown, unorderedEquals(sent));
    });

    test('the app marking a message seen during a run is respected', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      final seen = relay.message(dm, friend, 'already on screen');
      final unseen = relay.message(dm, friend, 'not yet');
      final release = relay.hold = Completer<void>();

      final wake = fixture.wake();
      await untilQueries(relay, 1);
      // The foreground app shows the message and records it.
      expect(
        await fixture.openStore().claim(
          relay.communityId,
          seen.id,
          DateTime.fromMillisecondsSinceEpoch(
            seen.createdAt * 1000,
            isUtc: true,
          ),
        ),
        isTrue,
      );
      release.complete();

      expect((await wake).notifications.map((n) => n.eventId), [unseen.id]);
    });

    test('a wake mid-run reruns once, and loses and repeats nothing', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      final before = relay.message(dm, friend, 'before the fetch');
      final release = relay.hold = Completer<void>();
      var passes = 0;
      final runner = PushWakeRunner((budget) {
        passes++;
        return fixture.wake(timeouts: PushWakeTimeouts(total: budget));
      });

      final first = runner.wake();
      await untilQueries(relay, 1);
      // A message arrives after the fetch started, and its wake finds a run
      // already going.
      final after = relay.message(dm, friend, 'after the fetch');
      final second = runner.wake();
      final third = runner.wake();
      release.complete();
      relay.hold = null;

      final results = await Future.wait([first, second, third]);

      expect(passes, 2);
      for (final result in results) {
        expect(result.notifications.map((n) => n.eventId), [
          after.id,
          before.id,
        ]);
      }

      // All passes share one budget: when the first pass leaves too little
      // of it, a wake mid-run does not start another pass. The run returns
      // what it found, and is incomplete, since the later wake's message was
      // never looked for and the caller must fall back for it.
      final short = PushWakeRunner(
        (budget) {
          passes++;
          return fixture.wake(timeouts: PushWakeTimeouts(total: budget));
        },
        budget: const Duration(seconds: 5),
        minimumPass: const Duration(seconds: 10),
      );
      final late = relay.message(dm, friend, 'during a slow pass');
      final slow = relay.hold = Completer<void>();
      final queries = relay.queries.length;
      final fourth = short.wake();
      await untilQueries(relay, queries + 1);
      final fifth = short.wake();
      slow.complete();
      relay.hold = null;

      for (final result in await Future.wait([fourth, fifth])) {
        expect(result.notifications.map((n) => n.eventId), [late.id]);
        expect(result.incomplete, isTrue);
      }
      expect(passes, 3);

      // A rerun that fails keeps what the first pass already claimed, and
      // reports the run incomplete, so an empty first pass still ends in the
      // generic notification.
      var failingPasses = 0;
      final failing = PushWakeRunner((budget) {
        if (++failingPasses > 1) throw StateError('storage unreadable');
        return fixture.wake(timeouts: PushWakeTimeouts(total: budget));
      });
      final kept = relay.message(dm, friend, 'before a failed rerun');
      final held = relay.hold = Completer<void>();
      final queriesBefore = relay.queries.length;
      final sixth = failing.wake();
      await untilQueries(relay, queriesBefore + 1);
      final seventh = failing.wake();
      held.complete();
      relay.hold = null;
      for (final result in await Future.wait([sixth, seventh])) {
        expect(result.notifications.map((n) => n.eventId), [kept.id]);
        expect(result.incomplete, isTrue);
      }
      expect(failingPasses, 2);

      failingPasses = 0;
      final emptyHeld = relay.hold = Completer<void>();
      final emptyBefore = relay.queries.length;
      final eighth = failing.wake();
      await untilQueries(relay, emptyBefore + 1);
      final ninth = failing.wake();
      emptyHeld.complete();
      relay.hold = null;
      for (final result in await Future.wait([eighth, ninth])) {
        expect(result.notifications, isEmpty);
        expect(result.incomplete, isTrue);
        expect(result.unreported, isFalse);
      }
      expect(failingPasses, 2);

      // A message lost by one pass stays lost, so a clean rerun still
      // reports it.
      var lostPasses = 0;
      final losing = PushWakeRunner((budget) async {
        final result = await fixture.wake(
          timeouts: PushWakeTimeouts(total: budget),
        );
        return ++lostPasses > 1
            ? result
            : PushWakeResult(
                notifications: result.notifications,
                unreported: true,
              );
      });
      final lostHeld = relay.hold = Completer<void>();
      final lostBefore = relay.queries.length;
      final tenth = losing.wake();
      await untilQueries(relay, lostBefore + 1);
      final eleventh = losing.wake();
      lostHeld.complete();
      relay.hold = null;
      for (final result in await Future.wait([tenth, eleventh])) {
        expect(result.incomplete, isFalse);
        expect(result.unreported, isTrue);
      }
      expect(lostPasses, 2);
    });
  });

  test('a first wake long after enrollment finds the message that caused it, '
      'and nothing older than a wake can be', () async {
    final relay = fixture.addCommunity();
    final dm = relay.dmChannel();
    final friend = relay.person('Friend');
    // Sent well before push was set up, and while the phone was unreachable.
    final before = relay.message(
      dm,
      friend,
      'before',
      age: const Duration(hours: 5),
    );
    // Sent after enrollment, but its wake expired at the relay long ago.
    final expired = relay.message(
      dm,
      friend,
      'expired',
      age: const Duration(hours: 2),
    );
    final missed = relay.message(
      dm,
      friend,
      'while the phone was away',
      age: const Duration(minutes: 50),
    );
    // Push was set up three hours ago, and no wake has run since.
    await fixture.openStore().recordBaseline(
      relay.communityId,
      pushWakeClock.subtract(const Duration(hours: 3)),
    );

    final result = await fixture.wake();
    expect(result.incomplete, isFalse);
    expect(result.notifications.map((n) => n.eventId), [missed.id]);
    expect(
      result.notifications.map((n) => n.eventId),
      isNot(anyOf(contains(before.id), contains(expired.id))),
    );
    // Shown now, so the next wake does not repeat it.
    expect((await fixture.wake()).notifications, isEmpty);
  });

  test('a community whose messages never notify reads only the last hour '
      'on every wake', () async {
    final relay = fixture.addCommunity();
    final dm = relay.dmChannel();
    // Push was set up two days ago, and since then only I have written, from
    // another device, more than the wake reads in its pages.
    await fixture.openStore().recordBaseline(
      relay.communityId,
      pushWakeClock.subtract(const Duration(days: 2)),
    );
    for (var i = 0; i < 300; i++) {
      relay.message(
        dm,
        relay.me,
        'from my laptop $i',
        at: pushWakeClock.subtract(Duration(hours: 2, minutes: i)),
      );
    }

    for (var wake = 0; wake < 2; wake++) {
      final before = relay.queries.length;
      final result = await fixture.wake();
      // Complete, so no generic alert is posted for it.
      expect(result.incomplete, isFalse);
      expect(result.notifications, isEmpty);
      expect(relay.queries.length - before, lessThan(3));
    }
  });

  group('a baseline written while the phone clock ran fast', () {
    // Turned on while the clock was 40 minutes fast; it has since been
    // corrected.
    Future<void> enableFast(FakePushRelay relay) =>
        DirectoryShownMessageStore(
          fixture.directory,
          now: () => pushWakeClock.add(const Duration(minutes: 40)),
        ).recordBaseline(
          relay.communityId,
          pushWakeClock.add(const Duration(minutes: 40)),
          restart: true,
        );

    test('does not hide the message that caused a wake', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      await enableFast(relay);
      final cause = relay.message(
        dm,
        friend,
        'just now',
        age: const Duration(minutes: 1),
      );

      final result = await fixture.wake();
      expect(result.notifications.map((n) => n.eventId), [cause.id]);
      expect((await fixture.wake()).notifications, isEmpty);
    });

    test('turned back on 90 seconds fast, through a wake that reaches no '
        'relay, does not show a notified message again', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      final notified = relay.message(
        dm,
        friend,
        'notified',
        age: const Duration(minutes: 14),
      );
      expect((await fixture.wake()).notifications.map((n) => n.eventId), [
        notified.id,
      ]);
      // Push turned off and back on with the clock 90 seconds fast.
      final ahead = pushWakeClock.add(const Duration(seconds: 90));
      await DirectoryShownMessageStore(
        fixture.directory,
        now: () => ahead,
      ).recordBaseline(relay.communityId, ahead, restart: true);
      relay.unreachable = true;
      await fixture.wake(at: ahead);
      relay.unreachable = false;
      // The clock has since been corrected.
      final fresh = relay.message(
        dm,
        friend,
        'just now',
        age: const Duration(minutes: 1),
      );

      final result = await fixture.wake();
      expect(result.notifications.map((n) => n.eventId), [fresh.id]);
    });

    test('turned back on a few seconds fast does not bring back the earlier '
        'opt-in', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      // Push was set up two days ago and nothing has been shown since.
      await fixture.openStore().recordBaseline(
        relay.communityId,
        pushWakeClock.subtract(const Duration(days: 2)),
      );
      // Sent while push was off.
      final whileOff = relay.message(
        dm,
        friend,
        'while off',
        age: const Duration(minutes: 40),
      );
      // Turned back on with the clock 3 seconds fast; it has since been
      // corrected.
      final ahead = pushWakeClock.add(const Duration(seconds: 3));
      await DirectoryShownMessageStore(
        fixture.directory,
        now: () => ahead,
      ).recordBaseline(relay.communityId, ahead, restart: true);
      final fresh = relay.message(
        dm,
        friend,
        'just now',
        age: const Duration(minutes: 1),
      );

      final result = await fixture.wake();
      expect(result.notifications.map((n) => n.eventId), [fresh.id]);
      expect(
        result.notifications.map((n) => n.eventId),
        isNot(contains(whileOff.id)),
      );
    });

    test('does not outrank a message shown after the correction', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      await enableFast(relay);
      // A wake after the correction showed this one.
      final shown = relay.message(
        dm,
        friend,
        'shown',
        age: const Duration(minutes: 30),
      );
      expect(
        await fixture.openStore().claim(
          relay.communityId,
          shown.id,
          DateTime.fromMillisecondsSinceEpoch(
            shown.createdAt * 1000,
            isUtc: true,
          ),
        ),
        isTrue,
      );
      // Its wake arrives 25 minutes late.
      final delayed = relay.message(
        dm,
        friend,
        'delayed',
        age: const Duration(minutes: 25),
      );

      final result = await fixture.wake();
      expect(result.notifications.map((n) => n.eventId), [delayed.id]);
    });
  });
}
