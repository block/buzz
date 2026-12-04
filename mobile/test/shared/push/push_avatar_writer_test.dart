import 'dart:async';
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:buzz/shared/push/push_avatar_cache.dart';
import 'package:buzz/shared/push/push_avatar_writer.dart';
import 'package:flutter_test/flutter_test.dart';

import '../../helpers/push_wake_fixture.dart';

/// A PNG of [width] by [height] pixels, as an avatar the app loaded.
Future<Uint8List> _png(int width, int height) async {
  final recorder = ui.PictureRecorder();
  ui.Canvas(recorder).drawRect(
    ui.Rect.fromLTWH(0, 0, width.toDouble(), height.toDouble()),
    ui.Paint()..color = const ui.Color(0xFF3366CC),
  );
  final image = await recorder.endRecording().toImage(width, height);
  final png = await image.toByteData(format: ui.ImageByteFormat.png);
  image.dispose();
  return png!.buffer.asUint8List();
}

Future<({int width, int height})> _size(Uint8List png) async {
  final codec = await ui.instantiateImageCodec(png);
  final frame = (await codec.getNextFrame()).image;
  final size = (width: frame.width, height: frame.height);
  frame.dispose();
  codec.dispose();
  return size;
}

void main() {
  late Directory directory;
  late PushWakeFixture fixture;

  setUp(() {
    directory = Directory.systemTemp.createTempSync('push_avatar_writer_test');
    fixture = PushWakeFixture(directory);
  });
  tearDown(() => directory.deleteSync(recursive: true));

  List<File> saved(Directory avatars) => avatars.existsSync()
      ? avatars.listSync().whereType<File>().toList()
      : const [];

  test('an avatar the app loaded is saved once, as a small circle, and the '
      'next wake shows it', () async {
    final relay = fixture.addCommunity();
    final avatars = fixture.avatarDirectory(relay.community);
    final picture = 'https://cdn.example.org/friend.png#still';
    final loaded = await _png(400, 300);
    final writer = PushAvatarWriter(Future.value(avatars));

    await writer.save(sender: 'friend', picture: picture, image: loaded);
    final file = saved(avatars).single;
    final written = file.lastModifiedSync();
    // Shown again this session, or by another widget: nothing is redone.
    await writer.save(sender: 'friend', picture: picture, image: loaded);
    expect(saved(avatars).single.lastModifiedSync(), written);
    expect(await _size(file.readAsBytesSync()), (width: 160, height: 160));

    relay.message(
      relay.dmChannel(),
      relay.person('Friend', picture: picture),
      'hi',
    );
    final result = await fixture.wake();
    expect(result.notifications.single.avatar, file.readAsBytesSync());
  });

  test(
    'a new session saves again only once the saved avatar expires',
    () async {
      final relay = fixture.addCommunity();
      final avatars = fixture.avatarDirectory(relay.community);
      const picture = 'https://cdn.example.org/friend.png';
      final loaded = await _png(80, 80);
      await PushAvatarWriter(
        Future.value(avatars),
      ).save(sender: 'friend', picture: picture, image: loaded);
      final file = saved(avatars).single;

      // Still fresh: a new session leaves it alone.
      final fresh = DateTime.now().subtract(const Duration(days: 1));
      file.setLastModifiedSync(fresh);
      await PushAvatarWriter(
        Future.value(avatars),
      ).save(sender: 'friend', picture: picture, image: loaded);
      expect(file.lastModifiedSync(), fresh);

      // Expired: the next session saves it again, at its own size.
      file.setLastModifiedSync(
        DateTime.now().subtract(
          PushAvatarCache.defaultMaxAge + const Duration(days: 1),
        ),
      );
      await PushAvatarWriter(
        Future.value(avatars),
      ).save(sender: 'friend', picture: picture, image: loaded);
      expect(file.lastModifiedSync().isAfter(fresh), isTrue);
      expect(await _size(file.readAsBytesSync()), (width: 80, height: 80));
    },
  );

  test('pictures a wake never looks up, the user\'s own, large inline ones '
      'and bytes that do not decode save nothing', () async {
    final relay = fixture.addCommunity();
    final avatars = fixture.avatarDirectory(relay.community);
    final writer = PushAvatarWriter(Future.value(avatars), self: 'me');
    final image = await _png(8, 8);
    await writer.save(
      sender: 'friend',
      picture: 'https://user:secret@cdn.example.org/a.png',
      image: image,
    );
    await writer.save(
      sender: 'friend',
      picture: 'https://cdn.example.org/b.png',
      image: Uint8List.fromList([1, 2]),
    );
    await writer.save(
      sender: 'ME',
      picture: 'https://cdn.example.org/me.png',
      image: image,
    );
    await writer.save(
      sender: 'friend',
      picture:
          'data:image/png;base64,${'A' * PushAvatarWriter.maxInlinePicture}',
      image: image,
    );
    expect(saved(avatars), isEmpty);
  });

  test('saves run one at a time from a bounded queue, and a dropped picture '
      'is queued again on its next load', () async {
    final relay = fixture.addCommunity();
    final avatars = fixture.avatarDirectory(relay.community);
    final opened = Completer<Directory?>();
    final writer = PushAvatarWriter(opened.future);
    final image = await _png(8, 8);
    String picture(int i) => 'https://cdn.example.org/$i.png';
    final queued = [
      for (var i = 0; i <= PushAvatarWriter.maxQueued; i++)
        writer.save(sender: 'friend', picture: picture(i), image: image),
    ];
    opened.complete(avatars);
    await Future.wait(queued);
    expect(saved(avatars), hasLength(PushAvatarWriter.maxQueued));

    // The one the full queue dropped saves on its next load.
    await writer.save(
      sender: 'friend',
      picture: picture(PushAvatarWriter.maxQueued),
      image: image,
    );
    expect(saved(avatars), hasLength(PushAvatarWriter.maxQueued + 1));
  });

  test('a wake still shows an avatar saved more than a week ago', () async {
    final relay = fixture.addCommunity();
    final cache = PushAvatarCache(fixture.avatarDirectory(relay.community));
    final thumb = Uint8List.fromList([1]);
    await cache.write('old', thumb);
    final saveTime = DateTime.now().subtract(PushAvatarCache.defaultMaxAge * 2);
    saved(cache.directory).single.setLastModifiedSync(saveTime);
    // The app would save it again, but until then a wake reads it.
    expect(await cache.isFresh('old'), isFalse);
    expect(await cache.read('old'), thumb);
  });

  test('the cache keeps the avatars shown most recently', () async {
    final relay = fixture.addCommunity();
    final directory = fixture.avatarDirectory(relay.community);
    final cache = PushAvatarCache(directory, maxFiles: 2);
    final thumb = Uint8List.fromList([1]);
    await cache.write('first', thumb);
    await cache.write('second', thumb);
    final saveTime = DateTime.now().subtract(const Duration(days: 1));
    for (final file in saved(directory)) {
      file
        ..setLastModifiedSync(saveTime)
        ..setLastAccessedSync(saveTime);
    }
    // Shown again since, so it outlasts a save shown less recently.
    expect(await cache.isFresh('first'), isTrue);
    await cache.write('third', thumb);
    expect(await cache.read('first'), thumb);
    expect(await cache.read('third'), thumb);
    expect(await cache.read('second'), isNull);
  });
}
