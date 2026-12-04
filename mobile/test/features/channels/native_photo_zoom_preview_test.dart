import 'dart:convert';
import 'dart:async';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/services.dart';

import 'package:buzz/features/channels/native_photo_zoom_preview.dart';
import 'package:buzz/shared/widgets/app_route_observer.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final messenger =
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
  final provider = MemoryImage(
    base64Decode(
      'iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEElEQVR4nGNgaPj/H4xhDABS0gn5PEa22gAAAABJRU5ErkJggg==',
    ),
  );
  // Locally generated 2x2 HEIC, encoded with macOS sips. Exercise the real codec.
  // Linux has no platform HEIC decoder; keep format routing covered there with
  // PNG pixels, while macOS exercises Apple's decoder with the real fixture.
  final heicProvider = Platform.isMacOS
      ? MemoryImage(
          base64Decode(
            'AAAAJGZ0eXBoZWljAAAAAG1pZjFNaVBybWlhZk1pSEJoZWljAAABh21ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAHBpY3QAAAAAAAAAAAAAAAAAAAAAJGRpbmYAAAAcZHJlZgAAAAAAAAABAAAADHVybCAAAAABAAAADnBpdG0AAAAAAAEAAAAjaWluZgAAAAAAAQAAABVpbmZlAgAAAAABAABodmMxAAAAAOdpcHJwAAAAxmlwY28AAAATY29scm5jbHgAAgACAAaAAAAADGNsbGkAywBAAAAAFGlzcGUAAAAAAAAAAgAAAAIAAAAJaXJvdAAAAAAQcGl4aQAAAAADCAgIAAAAcmh2Y0MBA3AAAACwAAAAAAAe8AD8/fj4AAALA6AAAQAXQAEMAf//A3AAAAMAsAAAAwAAAwAecCShAAEAJEIBAQNwAAADALAAAAMAAAMAHqAUIEHAoQQYh7kWVTcCAgYAgKIAAQAJRAHAYXLIRFNkAAAAGWlwbWEAAAAAAAAAAQABBoECAwWGhAAAAB5pbG9jAAAAAEQAAAEAAQAAAAEAAAG7AAAAPwAAAAFtZGF0AAAAAAAAAE8AAAA7KAGvovpGgXz/+yvev+23//+zsP1X/1Uf//NsCf9xTPdMsmf6IPnCObL7f8z6O/GSQi9hX4K3CEmyK4A=',
          ),
        )
      : provider;
  tearDown(() {
    debugDefaultTargetPlatformOverride = null;
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, null);
  });

  for (final source in [
    ('photo.jpg', null),
    ('photo.png', null),
    ('photo.HEIC?download=1', null),
    ('photo.heif', null),
    ('photo', 'image/png'),
    ('photo', 'image/heic'),
    ('photo', 'image/heif; charset=binary'),
  ]) {
    for (final outcome in [
      'closed',
      'reply',
      'unavailable',
      'bridge-error',
      null,
    ]) {
      testWidgets(
        'native photo preview handles ${source.$1} ${source.$2} $outcome and selected source bounds',
        (tester) async {
          debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
          final key = GlobalKey();
          late BuildContext context;
          await tester.pumpWidget(
            MaterialApp(
              home: Builder(
                builder: (value) {
                  context = value;
                  return Center(
                    child: SizedBox(key: key, width: 200, height: 200),
                  );
                },
              ),
            ),
          );
          Map<dynamic, dynamic>? presented;
          messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
            call,
          ) async {
            if (call.method == 'isSupported') return true;
            presented = call.arguments as Map;
            if (outcome == 'bridge-error') {
              throw PlatformException(code: 'presentation_failed');
            }
            return outcome;
          });
          final result = await tester.runAsync(
            () => NativePhotoZoomPreview.open(
              context: context,
              sourceKeys: [key],
              providers: [
                source.$1.toLowerCase().contains('hei') ||
                        (source.$2?.contains('hei') ?? false)
                    ? heicProvider
                    : provider,
              ],
              previewProviders: [
                source.$1.toLowerCase().contains('hei') ||
                        (source.$2?.contains('hei') ?? false)
                    ? heicProvider
                    : provider,
              ],
              urls: ['https://example.org/${source.$1}'],
              mimeTypes: [source.$2],
              initialIndex: 0,
              onSelect: (_) async {},
              labels: ['Selected photo'],
            ),
          );
          debugDefaultTargetPlatformOverride = null;
          expect(result, !['closed', 'reply'].contains(outcome));
          expect(presented?['labels'], ['Selected photo']);
          expect(presented?.containsKey('previews'), isFalse);
          expect(presented?['width'], 200);
          expect(presented?['height'], 200);
          expect(presented?['x'], 400);
          expect(presented?['y'], 300);
          expect(presented?['angle'], 0);
          expect(presented?['bytes'], isA<Uint8List>());
        },
        skip: !NativePhotoZoomPreview.enabled,
      );
    }
  }

  testWidgets(
    'native gallery selects the right URL and enforces action authority',
    (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      final keys = [GlobalKey(), GlobalKey()];
      late BuildContext context;
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (value) {
              context = value;
              return Row(
                children: [
                  for (final key in keys)
                    SizedBox(key: key, width: 100, height: 100),
                ],
              );
            },
          ),
        ),
      );
      final pendingPreview = _PendingPreview();
      final selected = <int>[];
      final actions = <String>[];
      var replied = false;
      const codec = StandardMethodCodec();
      Future<Object?> nativeCall(
        String method,
        Map<String, Object> args,
      ) async {
        final reply = Completer<Object?>();
        await messenger.handlePlatformMessage(
          NativePhotoZoomPreview.channel.name,
          codec.encodeMethodCall(MethodCall(method, args)),
          (data) {
            reply.complete(data == null ? null : codec.decodeEnvelope(data));
          },
        );
        return reply.future;
      }

      messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
        call,
      ) async {
        if (call.method == 'isSupported') return true;
        final args = call.arguments as Map;
        expect(args['initialIndex'], 1);
        expect(pendingPreview.frame.isCompleted, isFalse);
        expect(args.containsKey('previews'), isFalse);
        final codec = await ui.instantiateImageCodec(provider.bytes);
        final frame = await codec.getNextFrame();
        pendingPreview.frame.complete(ImageInfo(image: frame.image));
        codec.dispose();
        expect(args['canReply'], isTrue);
        expect(args['canDelete'], isFalse);
        final payload = <String, Object>{
          'session': args['session'] as int,
          'index': 1,
        };
        expect(await nativeCall('select', payload), isA<Map>());
        expect(await nativeCall('image', payload), isA<Uint8List>());
        expect(
          await nativeCall('preview', {...payload, 'index': 0}),
          isA<Uint8List>(),
        );
        await nativeCall('action', {...payload, 'action': 'copy'});
        await nativeCall('action', {...payload, 'action': 'delete'});
        await nativeCall('action', {...payload, 'index': 99, 'action': 'copy'});
        await nativeCall('action', {
          ...payload,
          'session': -1,
          'action': 'copy',
        });
        return 'reply';
      });
      final fallback = await tester.runAsync(
        () => NativePhotoZoomPreview.open(
          context: context,
          sourceKeys: keys,
          providers: [provider, provider],
          previewProviders: [pendingPreview, provider],
          urls: [
            'https://example.org/first.jpg',
            'https://example.org/second.jpg',
          ],
          labels: ['First', 'Second'],
          initialIndex: 1,
          onSelect: (index) async {
            selected.add(index);
          },
          onReply: () {
            replied = true;
          },
          actions: NativePhotoActions(
            canDelete: () => false,
            perform: (action, url) async {
              actions.add('$action:$url');
              return null;
            },
          ),
        ),
      );
      debugDefaultTargetPlatformOverride = null;
      expect(fallback, isFalse);
      expect(replied, isTrue);
      expect(selected, [1]);
      expect(actions, ['copy:https://example.org/second.jpg']);
    },
    skip: !NativePhotoZoomPreview.enabled,
  );

  testWidgets('native gallery checks delete permission again before deleting', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    final key = GlobalKey();
    late BuildContext context;
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (value) {
            context = value;
            return SizedBox(key: key, width: 100, height: 100);
          },
        ),
      ),
    );
    var allowed = true;
    final performed = <String>[];
    const codec = StandardMethodCodec();
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
      call,
    ) async {
      if (call.method == 'isSupported') return true;
      final args = call.arguments as Map;
      expect(args['canDelete'], isTrue);
      // Permission is withdrawn while the gallery is open.
      allowed = false;
      final reply = Completer<Object?>();
      await messenger.handlePlatformMessage(
        NativePhotoZoomPreview.channel.name,
        codec.encodeMethodCall(
          MethodCall('action', {
            'session': args['session'] as int,
            'index': 0,
            'action': 'delete',
          }),
        ),
        (data) =>
            reply.complete(data == null ? null : codec.decodeEnvelope(data)),
      );
      expect(await reply.future, isNull);
      return 'closed';
    });
    await tester.runAsync(
      () => NativePhotoZoomPreview.open(
        context: context,
        sourceKeys: [key],
        providers: [provider],
        urls: ['https://example.org/photo.jpg'],
        labels: ['Photo'],
        initialIndex: 0,
        onSelect: (_) async {},
        actions: NativePhotoActions(
          canDelete: () => allowed,
          perform: (action, url) async {
            performed.add(action);
            return null;
          },
        ),
      ),
    );
    debugDefaultTargetPlatformOverride = null;
    expect(allowed, isFalse);
    expect(performed, isEmpty);
  }, skip: !NativePhotoZoomPreview.enabled);

  testWidgets(
    'large native gallery loads only nearby requests and abandons work on move and close',
    (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      final key = GlobalKey();
      late BuildContext context;
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (value) {
              context = value;
              return SizedBox(key: key, width: 100, height: 100);
            },
          ),
        ),
      );
      final pending = List.generate(50, (_) => _PendingPreview());
      final requests = <Future<Object?>>[];
      const codec = StandardMethodCodec();
      Future<Object?> nativeCall(String method, int session, int index) async {
        final reply = Completer<Object?>();
        await messenger.handlePlatformMessage(
          NativePhotoZoomPreview.channel.name,
          codec.encodeMethodCall(
            MethodCall(method, {'session': session, 'index': index}),
          ),
          (data) =>
              reply.complete(data == null ? null : codec.decodeEnvelope(data)),
        );
        return reply.future;
      }

      messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
        call,
      ) async {
        if (call.method == 'isSupported') return true;
        final session = (call.arguments as Map)['session'] as int;
        expect(pending.where((p) => p.started), isEmpty);
        requests.add(nativeCall('preview', session, 1));
        requests.add(nativeCall('image', session, 2));
        expect(await nativeCall('preview', session, 49), isNull);
        await nativeCall('select', session, 25);
        expect(await Future.wait(requests), everyElement(isNull));
        expect(pending[1].abandoned, isTrue);
        expect(pending[2].abandoned, isTrue);
        requests.add(nativeCall('preview', session, 24));
        requests.add(nativeCall('image', session, 26));
        // Drain delivery, without resolving either image, then dismiss.
        await nativeCall('preview', session, 49);
        expect(pending.where((p) => p.started).length, 4);
        return 'closed';
      });
      await tester.runAsync(() async {
        expect(
          await NativePhotoZoomPreview.open(
            context: context,
            sourceKeys: List.filled(50, key),
            providers: pending,
            previewProvider: provider,
            previewProviders: pending,
            urls: List.generate(50, (i) => 'https://example.org/$i.jpg'),
            labels: List.generate(50, (i) => 'Photo $i'),
            initialIndex: 0,
            onSelect: (_) async {},
          ),
          isFalse,
        );
        expect(pending[24].abandoned, isTrue);
        expect(pending[26].abandoned, isTrue);
        expect(await Future.wait(requests), everyElement(isNull));
        // Late provider completion cannot resurrect a closed native session.
        for (final load in pending.where((p) => p.started)) {
          final imageCodec = await ui.instantiateImageCodec(provider.bytes);
          final frame = await imageCodec.getNextFrame();
          load.frame.complete(ImageInfo(image: frame.image));
          imageCodec.dispose();
        }
      });
      await tester.pump();
      expect(tester.takeException(), isNull);
      debugDefaultTargetPlatformOverride = null;
    },
    skip: !NativePhotoZoomPreview.enabled,
  );

  testWidgets('unsupported formats retain all frames in Flutter', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    // Two one-pixel frames, red then blue, with a 100ms frame delay.
    final animated = base64Decode(
      'R0lGODlhAQABAIAAAP8AAAAA/yH5BAAKAAAALAAAAAABAAEAAAICRAEAIfkEAAoAAAAsAAAAAAEAAQAAAgJMAQA7',
    );
    final image = MemoryImage(animated);
    late BuildContext context;
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (value) {
            context = value;
            return const SizedBox();
          },
        ),
      ),
    );
    var bridgeCalls = 0;
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
      _,
    ) async {
      bridgeCalls++;
      return false;
    });
    for (final source in [
      ('https://example.org/photo.webp', null),
      ('https://example.org/photo.jpg', 'image/gif'),
      ('https://example.org/photo', 'image/webp'),
      ('https://example.org/photo', null),
    ]) {
      expect(
        await NativePhotoZoomPreview.open(
          context: context,
          sourceKeys: [GlobalKey(), GlobalKey()],
          providers: [provider, image],
          urls: ['https://example.org/still.jpg', source.$1],
          mimeTypes: ['image/jpeg', source.$2],
          labels: ['Still', 'Animated'],
          initialIndex: 0,
          onSelect: (_) async {},
        ),
        isTrue,
      );
    }
    expect(
      bridgeCalls,
      0,
      reason: 'Other formats must retain the existing fallback',
    );
    await tester.runAsync(() async {
      final codec = await ui.instantiateImageCodec(animated);
      expect(codec.frameCount, 2);
      final first = await codec.getNextFrame();
      final second = await codec.getNextFrame();
      final firstPixels = await first.image.toByteData();
      final secondPixels = await second.image.toByteData();
      expect(
        firstPixels!.buffer.asUint8List(),
        isNot(secondPixels!.buffer.asUint8List()),
      );
      first.image.dispose();
      second.image.dispose();
      codec.dispose();
    });
    debugDefaultTargetPlatformOverride = null;
  });

  testWidgets('animated PNG forwards changing frames and stops on close', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    final key = GlobalKey();
    late BuildContext context;
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (value) {
            context = value;
            return SizedBox(key: key, width: 100, height: 100);
          },
        ),
      ),
    );
    // Locally generated two-frame APNG, red then blue.
    final frames = await tester.runAsync(() async {
      final codec = await ui.instantiateImageCodec(
        base64Decode(
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACGFjVEwAAAACAAAAAPONk3AAAAAaZmNUTAAAAAAAAAABAAAAAQAAAAAAAAAAAAEACgAAWn8w0AAAAA1JREFUeJxj+M/A8B8ABQAB/4mZPR0AAAAaZmNUTAAAAAEAAAABAAAAAQAAAAAAAAAAAAEACgAAwQzaBAAAABFmZEFUAAAAAnicY2Bg+P8fAAMCAf/1e6XXAAAAAElFTkSuQmCC',
        ),
      );
      try {
        expect(codec.frameCount, 2);
        return [
          (await codec.getNextFrame()).image,
          (await codec.getNextFrame()).image,
        ];
      } finally {
        codec.dispose();
      }
    });
    final animated = _StreamingImage();
    late Completer<Uint8List> update;
    Uint8List? initial;
    var updates = 0;
    const codec = StandardMethodCodec();
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
      call,
    ) async {
      if (call.method == 'isSupported') return true;
      final args = call.arguments as Map;
      if (call.method == 'imageFrame') {
        updates++;
        expect(args['index'], 0);
        update.complete(args['bytes'] as Uint8List);
        return null;
      }
      final first = Completer<Object?>();
      unawaited(
        messenger.handlePlatformMessage(
          NativePhotoZoomPreview.channel.name,
          codec.encodeMethodCall(
            MethodCall('image', {'session': args['session'], 'index': 0}),
          ),
          (data) => first.complete(codec.decodeEnvelope(data!)),
        ),
      );
      await animated.started.future.timeout(
        const Duration(seconds: 5),
        onTimeout: () => throw StateError('Image was not requested'),
      );
      animated.completer.emit(ImageInfo(image: frames![0]));
      initial =
          await first.future.timeout(
                const Duration(seconds: 5),
                onTimeout: () =>
                    throw StateError('First frame did not complete'),
              )
              as Uint8List;
      animated.completer.emit(ImageInfo(image: frames[1]));
      await update.future.timeout(
        const Duration(seconds: 5),
        onTimeout: () => throw StateError('Continuing frame did not arrive'),
      );
      return 'closed';
    });
    await tester.runAsync(() async {
      update = Completer<Uint8List>();
      expect(
        await NativePhotoZoomPreview.open(
          context: context,
          sourceKeys: [key],
          providers: [animated],
          previewProvider: provider,
          urls: ['https://example.org/animated.png'],
          labels: ['Animated PNG'],
          initialIndex: 0,
          onSelect: (_) async {},
        ),
        isFalse,
      );
      expect(await update.future, isNot(orderedEquals(initial!)));
    });
    expect(animated.completer.listening, isFalse);
    expect(updates, 1);
    debugDefaultTargetPlatformOverride = null;
  }, skip: !NativePhotoZoomPreview.enabled);

  testWidgets('video tap presents only AVKit, including in a mixed stack', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;

    final key = GlobalKey();
    await tester.pumpWidget(
      MaterialApp(
        home: Center(
          child: RepaintBoundary(
            key: key,
            child: const SizedBox(width: 80, height: 60),
          ),
        ),
      ),
    );
    final calls = <String>[];
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
      call,
    ) async {
      calls.add(call.method);
      if (call.method == 'isSupported') return true;
      expect(call.arguments['path'], '/temporary/clip.mp4');
      expect(call.arguments['bytes'], isA<Uint8List>());
      expect(call.arguments['width'], 80);
      expect(call.arguments['height'], 60);
      return 'closed';
    });
    final poster = _PendingPreview();
    final fallback = await tester.runAsync(
      () => NativePhotoZoomPreview.open(
        context: key.currentContext!,
        sourceKeys: [GlobalKey(), key],
        providers: [provider, poster],
        urls: ['album.gif', 'clip.mp4'],
        labels: ['Photo', 'Clip'],
        initialIndex: 1,
        videoIndices: {1},
        loadVideo: (index) async {
          expect(index, 1);
          return '/temporary/clip.mp4';
        },
        onSelect: (_) async {},
      ),
    );
    expect(fallback, isFalse);
    expect(calls, ['isSupported', 'presentVideo']);
    expect(poster.started, isFalse);
    debugDefaultTargetPlatformOverride = null;
  }, skip: !NativePhotoZoomPreview.enabled);

  testWidgets('cancelling a slow video load prevents late presentation', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    final key = GlobalKey();
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: SizedBox(key: key)),
      ),
    );
    final calls = <String>[];
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
      call,
    ) async {
      calls.add(call.method);
      return true;
    });
    final download = Completer<String?>();
    final opening = NativePhotoZoomPreview.open(
      context: key.currentContext!,
      sourceKeys: [key],
      providers: [provider],
      urls: ['clip.mp4'],
      labels: ['Clip'],
      initialIndex: 0,
      videoIndices: {0},
      loadVideo: (_) => download.future,
      onSelect: (_) async {},
    );
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));
    await tester.pumpAndSettle();
    expect(find.text('Loading video…'), findsOneWidget);
    await tester.tap(find.byType(TextButton));
    await tester.pumpAndSettle();
    expect(await opening, isFalse);
    download.complete('/temporary/clip.mp4');
    await tester.pump();
    expect(calls, ['isSupported']);
    debugDefaultTargetPlatformOverride = null;
  }, skip: !NativePhotoZoomPreview.enabled);

  testWidgets('covering the workspace cancels a video in its nested route', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    final rootNavigator = GlobalKey<NavigatorState>();
    final thumbnail = GlobalKey();
    await tester.pumpWidget(
      MaterialApp(
        navigatorKey: rootNavigator,
        navigatorObservers: [appRouteObserver],
        home: Navigator(
          onGenerateRoute: (_) => MaterialPageRoute<void>(
            builder: (_) => Scaffold(body: SizedBox(key: thumbnail)),
          ),
        ),
      ),
    );
    final calls = <String>[];
    messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
      call,
    ) async {
      calls.add(call.method);
      return call.method == 'isSupported' ? true : 'closed';
    });
    final source = thumbnail.currentContext!;
    final route = ModalRoute.of(source)!;
    final download = Completer<String?>();
    final opening = NativePhotoZoomPreview.open(
      context: source,
      sourceKeys: [thumbnail],
      providers: [provider],
      urls: ['clip.mp4'],
      labels: ['Clip'],
      initialIndex: 0,
      videoIndices: {0},
      loadVideo: (_) => download.future,
      onSelect: (_) async {},
    );
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 300));
    await tester.pumpAndSettle();
    expect(find.text('Loading video…'), findsOneWidget);

    bool? needsFallback;
    unawaited(opening.then((result) => needsFallback = result));
    unawaited(
      rootNavigator.currentState!.push(
        MaterialPageRoute<void>(
          builder: (_) => const Scaffold(body: Text('Search')),
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(find.text('Search'), findsOneWidget);
    expect(source.mounted && route.isCurrent, isTrue);
    expect(needsFallback, isFalse, reason: 'Cancel before the download ends');
    download.complete('/temporary/clip.mp4');
    await tester.pump();
    expect(calls, ['isSupported']);
    debugDefaultTargetPlatformOverride = null;
  }, skip: !NativePhotoZoomPreview.enabled);

  testWidgets(
    'unsupported platform preserves existing gallery without decoding',
    (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      late BuildContext context;
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (value) {
              context = value;
              return const SizedBox();
            },
          ),
        ),
      );
      messenger.setMockMethodCallHandler(NativePhotoZoomPreview.channel, (
        call,
      ) async {
        expect(call.method, 'isSupported');
        return false;
      });
      expect(
        await NativePhotoZoomPreview.open(
          context: context,
          sourceKeys: [GlobalKey()],
          providers: [provider],
          urls: ['https://example.org/photo.jpg'],
          initialIndex: 0,
          onSelect: (_) async {},
          labels: ['Photo'],
        ),
        isTrue,
      );
      debugDefaultTargetPlatformOverride = null;
    },
  );
}

class _PendingPreview extends ImageProvider<_PendingPreview> {
  late final frame = Completer<ImageInfo>();
  bool started = false;
  bool abandoned = false;
  @override
  Future<_PendingPreview> obtainKey(ImageConfiguration configuration) =>
      SynchronousFuture(this);
  @override
  ImageStreamCompleter loadImage(
    _PendingPreview key,
    ImageDecoderCallback decode,
  ) {
    started = true;
    return OneFrameImageStreamCompleter(frame.future)
      ..addOnLastListenerRemovedCallback(() {
        abandoned = true;
      });
  }
}

class _StreamingImage extends ImageProvider<_StreamingImage> {
  final completer = _StreamingCompleter();
  late final started = Completer<void>();
  @override
  Future<_StreamingImage> obtainKey(ImageConfiguration configuration) =>
      SynchronousFuture(this);
  @override
  void resolveStreamForKey(
    ImageConfiguration configuration,
    ImageStream stream,
    _StreamingImage key,
    ImageErrorListener handleError,
  ) {
    stream.setCompleter(completer);
    started.complete();
  }
}

class _StreamingCompleter extends ImageStreamCompleter {
  bool get listening => hasListeners;
  void emit(ImageInfo info) => setImage(info);
}
