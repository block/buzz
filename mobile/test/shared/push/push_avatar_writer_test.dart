import 'dart:async';
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:buzz/shared/push/push_avatar_cache.dart';
import 'package:buzz/shared/push/push_avatar_writer.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:image/image.dart' as img;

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
    final writer = _writer(Future.value(avatars));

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
      await _writer(
        Future.value(avatars),
      ).save(sender: 'friend', picture: picture, image: loaded);
      final file = saved(avatars).single;

      // Still fresh: a new session leaves it alone.
      final fresh = DateTime.now().subtract(const Duration(days: 1));
      file.setLastModifiedSync(fresh);
      await _writer(
        Future.value(avatars),
      ).save(sender: 'friend', picture: picture, image: loaded);
      expect(file.lastModifiedSync(), fresh);

      // Expired: the next session saves it again, at its own size.
      file.setLastModifiedSync(
        DateTime.now().subtract(
          PushAvatarCache.defaultMaxAge + const Duration(days: 1),
        ),
      );
      await _writer(
        Future.value(avatars),
      ).save(sender: 'friend', picture: picture, image: loaded);
      expect(file.lastModifiedSync().isAfter(fresh), isTrue);
      expect(await _size(file.readAsBytesSync()), (width: 80, height: 80));
    },
  );

  test('an animated avatar is saved at the thumbnail size, and one too big '
      'to decode whole is skipped', () async {
    // Multi-frame codecs decode every frame at full size, whatever size is
    // asked for.
    final small = _gif(480, 480);
    final frame = await ui.instantiateImageCodecWithSize(
      await ui.ImmutableBuffer.fromUint8List(small),
      getTargetSize: (_, _) => const ui.TargetImageSize(width: 10, height: 10),
    );
    expect(frame.frameCount, 2);
    final first = (await frame.getNextFrame()).image;
    expect(first.width, 480);
    first.dispose();
    frame.dispose();

    final thumbnail = await pushAvatarThumbnail(small);
    expect(await _size(thumbnail!), (
      width: pushAvatarThumbnailSize,
      height: pushAvatarThumbnailSize,
    ));
    expect(await pushAvatarThumbnail(_gif(2048, 2048)), isNull);
  });

  test('pictures a wake never looks up, the user\'s own, large inline ones '
      'and bytes that do not decode save nothing', () async {
    final relay = fixture.addCommunity();
    final avatars = fixture.avatarDirectory(relay.community);
    final writer = _writer(Future.value(avatars), self: 'me');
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
    final oversized =
        'data:image/png;base64,${'A' * PushAvatarWriter.maxInlinePicture}';
    await writer.save(sender: 'friend', picture: oversized, image: image);
    // Padding in front doesn't get one past the limit.
    await writer.save(
      sender: 'friend',
      picture:
          '   ${oversized.substring(0, PushAvatarWriter.maxInlinePicture - 2)}',
      image: image,
    );
    expect(pushAvatarCacheKey('  $oversized'), isNull);
    expect(saved(avatars), isEmpty);
  });

  test('saves run one at a time from a bounded queue, and a dropped picture '
      'is queued again on its next load', () async {
    final relay = fixture.addCommunity();
    final avatars = fixture.avatarDirectory(relay.community);
    final opened = Completer<Directory?>();
    final writer = _writer(opened.future);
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

  group('eviction', () {
    late Directory avatars;
    late PushAvatarWriter writer;
    late Uint8List image;
    const maxFiles = 4;

    setUp(() async {
      final relay = fixture.addCommunity();
      avatars = fixture.avatarDirectory(relay.community);
      writer = _writer(
        Future.value(avatars),
        cache: (directory) => PushAvatarCache(directory, maxFiles: maxFiles),
        // Only [PushAvatarWriter.flush] stands for a pause here.
        idleEviction: const Duration(hours: 1),
      );
      image = await _png(8, 8);
    });

    Future<void> save(int i) => writer.save(
      sender: 'friend',
      picture: 'https://cdn.example.org/$i.png',
      image: image,
    );

    test('spaced saves are scanned with the session\'s first write and then '
        'every few writes, not one by one', () async {
      // The session's first write clears what an earlier one left.
      final cache = PushAvatarCache(avatars);
      for (var i = 0; i < maxFiles + 3; i++) {
        await cache.write('left $i', Uint8List.fromList([i + 1]), evict: false);
      }
      await save(0);
      expect(saved(avatars), hasLength(maxFiles));

      // Each later save arrives after the one before it finished.
      for (var i = 1; i < PushAvatarWriter.evictEvery; i++) {
        await save(i);
      }
      expect(
        saved(avatars),
        hasLength(maxFiles + PushAvatarWriter.evictEvery - 1),
      );
      await save(PushAvatarWriter.evictEvery);
      expect(saved(avatars), hasLength(maxFiles));

      // Once saves pause, one pass covers the writes since the last.
      await save(PushAvatarWriter.evictEvery + 1);
      expect(saved(avatars), hasLength(maxFiles + 1));
      await writer.flush();
      expect(saved(avatars), hasLength(maxFiles));
    });

    test('a sustained stream stays within the limit plus one batch', () async {
      var most = 0;
      for (var round = 0; round < 4; round++) {
        final batch = [
          for (var i = 0; i < PushAvatarWriter.maxQueued; i++)
            save(round * PushAvatarWriter.maxQueued + i).then((_) {
              final count = saved(avatars).length;
              if (count > most) most = count;
            }),
        ];
        await Future.wait(batch);
      }
      expect(most, lessThanOrEqualTo(maxFiles + PushAvatarWriter.evictEvery));
      await writer.flush();
      expect(saved(avatars), hasLength(maxFiles));
    });

    test('a write still running when the saves pause is evicted after it '
        'finishes, with no flush', () async {
      final cache = _GatedCache(avatars, maxFiles: maxFiles);
      // No real wait: the idle timer runs at the next turn of the event loop.
      final writer = _writer(
        Future.value(avatars),
        cache: (_) => cache,
        idleEviction: Duration.zero,
      );
      Future<void> save(int i) => writer.save(
        sender: 'friend',
        picture: 'https://cdn.example.org/$i.png',
        image: image,
      );
      for (var i = 0; i < maxFiles; i++) {
        await cache.write('left $i', Uint8List.fromList([i + 1]), evict: false);
      }
      await save(0);
      expect(saved(avatars), hasLength(maxFiles));
      final evictions = cache.evictions;

      // The last save's idle timer fires while its write is still held, so
      // there is nothing to evict yet.
      final gate = cache.gate = Completer<void>();
      final last = save(1);
      await cache.entered.future.timeout(const Duration(seconds: 1));
      await Future<void>.delayed(Duration.zero);
      await Future<void>.delayed(Duration.zero);
      expect(cache.evictions, evictions);
      gate.complete();
      await last;
      expect(saved(avatars), hasLength(maxFiles + 1));

      // The finished write still gets its pass once the writer is idle.
      await cache.evicted.future.timeout(const Duration(seconds: 1));
      expect(saved(avatars), hasLength(maxFiles));
    });

    test(
      'dispose completes every save and writes none of the queued ones',
      () async {
        final cache = _GatedCache(avatars, maxFiles: maxFiles);
        final writer = _writer(Future.value(avatars), cache: (_) => cache);
        final gate = cache.gate = Completer<void>();
        final saves = [
          for (var i = 0; i < 4; i++)
            writer.save(
              sender: 'friend',
              picture: 'https://cdn.example.org/$i.png',
              image: image,
            ),
        ];
        await cache.entered.future.timeout(const Duration(seconds: 1));

        writer.dispose();
        gate.complete();
        await Future.wait(saves).timeout(const Duration(seconds: 1));

        // Only the write already running lands.
        expect(saved(avatars), hasLength(1));
        expect(
          await cache.read(
            pushAvatarCacheKey('https://cdn.example.org/0.png')!,
          ),
          isNotNull,
        );
      },
    );
  });
}

/// A writer disposed when the test ends.
PushAvatarWriter _writer(
  Future<Directory?> directory, {
  String? self,
  PushAvatarCache Function(Directory)? cache,
  Duration idleEviction = PushAvatarWriter.defaultIdleEviction,
}) {
  final writer = PushAvatarWriter(
    directory,
    self: self,
    cache: cache,
    idleEviction: idleEviction,
  );
  addTearDown(writer.dispose);
  return writer;
}

/// A cache whose next write waits on [gate], and that reports evictions.
class _GatedCache extends PushAvatarCache {
  _GatedCache(super.directory, {super.maxFiles});

  Completer<void>? gate;
  final entered = Completer<void>();
  Completer<void> evicted = Completer<void>();
  int evictions = 0;

  @override
  Future<void> write(
    String source,
    Uint8List thumbnail, {
    bool evict = true,
  }) async {
    final held = gate;
    if (held != null) {
      gate = null;
      if (!entered.isCompleted) entered.complete();
      await held.future;
    }
    await super.write(source, thumbnail, evict: evict);
  }

  @override
  Future<void> evict() async {
    await super.evict();
    evictions++;
    final done = evicted;
    evicted = Completer<void>();
    done.complete();
  }
}

/// A two-frame animated GIF, [width] by [height].
Uint8List _gif(int width, int height) {
  final animation = img.Image(width: width, height: height)
    ..clear(img.ColorRgb8(200, 40, 40));
  animation.addFrame(
    img.Image(width: width, height: height)..clear(img.ColorRgb8(40, 40, 200)),
  );
  return img.encodeGif(animation);
}
