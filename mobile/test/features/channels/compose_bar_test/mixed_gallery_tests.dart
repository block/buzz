part of '../compose_bar_test.dart';

class _MixedGalleryService extends _FakeVideoUploadService {
  _MixedGalleryService(super.video);
  final uploaded = <String>[];
  @override
  Future<Uint8List?> prepareVideoPoster(String path) async => _gifBytes;
  @override
  Future<List<XFile>> pickGalleryImages() async => [
    XFile.fromData(_pngBytes, name: 'photo.png'),
    video,
  ];
  @override
  Future<BlobDescriptor> uploadImage(
    XFile image, {
    ValueChanged<double>? onProgress,
    UploadCancellationToken? cancellationToken,
  }) async {
    uploaded.add('image');
    return const BlobDescriptor(
      url: 'https://relay.example/photo.png',
      sha256: 'photo',
      size: 10,
      type: 'image/png',
      uploaded: 1,
    );
  }

  @override
  Future<BlobDescriptor> uploadVideo(
    XFile video, {
    ValueChanged<double>? onProgress,
    UploadCancellationToken? cancellationToken,
  }) async {
    uploaded.add('video');
    return super.uploadVideo(
      video,
      onProgress: onProgress,
      cancellationToken: cancellationToken,
    );
  }
}

void _mixedGalleryTests() {
  testWidgets(
    'GIF sends the original URL without imeta and reports after delivery',
    (tester) async {
      const channel = MethodChannel('buzz/native_emoji_picker');
      final messenger = tester.binding.defaultBinaryMessenger;
      messenger.setMockMethodCallHandler(channel, (_) async => true);
      addTearDown(() => messenger.setMockMethodCallHandler(channel, null));
      final events = <String>[];
      final base = Uri.parse('http://localhost:3000');
      final capability = GifCapability(base)
        ..update({
          'supported_extensions': ['buzz-gif'],
          'gif': {'provider': 'klipy', 'search': '/search', 'share': '/share'},
        });
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _TrayPickerService(),
          overrides: [
            gifCapabilityProvider(base).overrideWithValue(capability),
            mediaHttpClientProvider.overrideWithValue(
              http_testing.MockClient((req) async {
                switch (req.url.path) {
                  case '/search':
                    return http.Response(
                      '{"data":{"data":[{"type":"gif","slug":"cat","title":"[ Cat ]","file":{"hd":{"gif":{"url":"https://cdn.example/large.gif"}},"md":{"gif":{"url":"https://cdn.example/medium(cat).gif"}},"sm":{"webp":{"url":"https://cdn.example/small.webp"}}}}]}}',
                      200,
                    );
                  case '/share':
                    events.add('share');
                    return http.Response('', 503);
                  default:
                    throw StateError('Unexpected request');
                }
              }),
            ),
          ],
          onSend: (text, mentions, {mediaTags = const []}) async {
            events.add('sent $text $mediaTags');
          },
        ),
      );
      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Emoji'));
      await tester.pumpAndSettle();
      Future<dynamic> native(String method, [Object? args]) async {
        dynamic value;
        await messenger.handlePlatformMessage(
          channel.name,
          channel.codec.encodeMethodCall(MethodCall(method, args)),
          (reply) {
            value = channel.codec.decodeEnvelope(reply!);
          },
        );
        return value;
      }

      await native('gifSearch', {'id': 1, 'query': 'cat'});
      expect(await native('selectGif', 'cat'), true);
      expect(await native('selectGif', 'cat'), false);
      await native('dismissed');
      await tester.pumpAndSettle();
      expect(find.byTooltip('Remove attachment'), findsOneWidget);
      expect(events, isEmpty);
      await _expandComposer(tester);
      await _tapComposerControl(tester, 'Send');
      await tester.pumpAndSettle();
      expect(events, [
        'sent ![Cat](https://cdn.example/medium%28cat%29.gif) []',
        'share',
      ]);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );

  for (final filename in [
    'camera.MOV',
    'clip.mp4',
    'clip.m4v',
    'clip.3gpp',
    'clip.3g2',
  ]) {
    testWidgets('Photos queues $filename as a video alongside photos', (
      tester,
    ) async {
      // XFile.fromData ignores its name on IO platforms; picker results are paths.
      final video = XFile('/fixtures/$filename');
      final service = _MixedGalleryService(video);
      String? sent;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: service,
          onSend:
              (content, mentions, {mediaTags = const <List<String>>[]}) async {
                sent = content;
              },
        ),
      );
      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();
      expect(find.byTooltip('Remove attachment'), findsNWidgets(2));
      expect(service.uploaded, isEmpty);
      expect(
        find.byWidgetPredicate(
          (widget) =>
              widget is Image &&
              widget.image is MemoryImage &&
              identical((widget.image as MemoryImage).bytes, _gifBytes),
        ),
        findsOneWidget,
      );
      await _expandComposer(tester);
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await tester.pumpAndSettle();
      expect(service.uploaded, ['image', 'video']);
      expect(service.uploadedVideo, same(video));
      expect(sent, contains('![video]'));
    });
  }
}
