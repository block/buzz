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

    await writer.save(picture, loaded);
    final file = saved(avatars).single;
    final written = file.lastModifiedSync();
    // Shown again this session, or by another widget: nothing is redone.
    await writer.save(picture, loaded);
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
      await PushAvatarWriter(Future.value(avatars)).save(picture, loaded);
      final file = saved(avatars).single;

      // Still fresh: a new session leaves it alone.
      final fresh = DateTime.now().subtract(const Duration(days: 1));
      file.setLastModifiedSync(fresh);
      await PushAvatarWriter(Future.value(avatars)).save(picture, loaded);
      expect(file.lastModifiedSync(), fresh);

      // Expired: the next session saves it again, at its own size.
      file.setLastModifiedSync(
        DateTime.now().subtract(
          PushAvatarCache.defaultMaxAge + const Duration(days: 1),
        ),
      );
      await PushAvatarWriter(Future.value(avatars)).save(picture, loaded);
      expect(file.lastModifiedSync().isAfter(fresh), isTrue);
      expect(await _size(file.readAsBytesSync()), (width: 80, height: 80));
    },
  );

  test('pictures a wake never looks up, and bytes that do not decode, save '
      'nothing', () async {
    final relay = fixture.addCommunity();
    final avatars = fixture.avatarDirectory(relay.community);
    final writer = PushAvatarWriter(Future.value(avatars));
    await writer.save(
      'https://user:secret@cdn.example.org/a.png',
      await _png(8, 8),
    );
    await writer.save(
      'https://cdn.example.org/b.png',
      Uint8List.fromList([1, 2]),
    );
    expect(saved(avatars), isEmpty);
  });
}
