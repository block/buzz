import 'package:buzz/shared/widgets/buzz_agent_icon.dart';
import 'package:buzz/features/channels/local_send_bubble_surface.dart';
import 'dart:async';
import 'dart:convert';
import 'package:http/testing.dart';
import 'package:buzz/shared/widgets/media_loading_placeholder.dart';
import 'package:buzz/shared/widgets/skeleton.dart';
import 'dart:ui' as ui;

import 'package:flutter/rendering.dart'
    show RenderParagraph, RenderRepaintBoundary;

import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import 'package:buzz/shared/widgets/page_indicator.dart';
import 'package:flutter/semantics.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:gpt_markdown/gpt_markdown.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:hooks_riverpod/misc.dart';
import 'package:http/http.dart' as http;
import 'package:just_audio/just_audio.dart' as audio;
import 'package:buzz/shared/theme/buzz_icons.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/message_content.dart';
import 'package:buzz/features/channels/message_long_press_region.dart';
import 'package:buzz/features/channels/message_content/edited_marker.dart';
import 'package:buzz/features/channels/media_viewer_page.dart';
import 'package:buzz/features/channels/voice_note_attachment.dart';
import 'package:buzz/features/channels/voice_note_waveform.dart';
import 'package:buzz/features/channels/voice_note_recording.dart';
import 'package:buzz/shared/deeplink/deep_link.dart';
import 'package:buzz/shared/deeplink/pending_deep_link_provider.dart';
import 'package:buzz/shared/emoji/emoji_only.dart';
import 'package:buzz/shared/hosted/builderlab_account.dart';
import 'package:buzz/shared/hosted/hosted_relay_auth.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/widgets/buzz_loading_indicator.dart';

import '../../helpers/message_link_finders.dart';

part 'message_content_bubble_cases.dart';
part 'message_carousel_preview_cases.dart';
part 'message_stack_cases.dart';

Widget _testable(
  Widget child, {
  List<Override> overrides = const [],
  bool disableAnimations = false,
  bool dark = false,
  ThemeData? theme,
}) {
  return ProviderScope(
    overrides: [
      appLifecycleProvider.overrideWith(_ResumedLifecycle.new),
      ...overrides,
    ],
    child: MaterialApp(
      theme: theme ?? (dark ? AppTheme.dark() : AppTheme.light()),
      // Use MaterialApp.builder so the MediaQuery override (including
      // disableAnimations) applies to every pushed route, not just the
      // home scaffold.  Navigator-pushed routes (e.g. MediaVideoViewerPage)
      // skip a home-level Builder wrapper entirely.
      builder: (context, child) => MediaQuery(
        data: MediaQuery.of(
          context,
        ).copyWith(disableAnimations: disableAnimations),
        // AppMarkdownTheme must wrap all routes that render message content.
        child: AppMarkdownTheme(child: child!),
      ),
      home: Scaffold(body: child),
    ),
  );
}

/// Answers connectivity queries, which tables' scroll views trigger.
void _mockConnectivity(WidgetTester tester) {
  const connectivity = MethodChannel(
    'dev.fluttercommunity.plus/connectivity_status',
  );
  final messenger = tester.binding.defaultBinaryMessenger;
  messenger.setMockMethodCallHandler(connectivity, (_) async => null);
  addTearDown(() => messenger.setMockMethodCallHandler(connectivity, null));
}

/// The RGBA pixels of the [RepaintBoundary] at [key], at a pixel ratio of 1.
Future<({int width, Uint8List bytes})> _capturePixels(
  WidgetTester tester,
  GlobalKey key,
) async => (await tester.runAsync(() async {
  final boundary =
      key.currentContext!.findRenderObject()! as RenderRepaintBoundary;
  final image = await boundary.toImage(pixelRatio: 1);
  final data = (await image.toByteData(format: ui.ImageByteFormat.rawRgba))!;
  final width = image.width;
  image.dispose();
  return (width: width, bytes: Uint8List.fromList(data.buffer.asUint8List()));
}))!;

/// How many pixels differ between [before] and [after], counting only
/// columns that pass [where].
int _changedPixels(
  ({int width, Uint8List bytes}) before,
  ({int width, Uint8List bytes}) after, {
  bool Function(int x)? where,
}) {
  expect(after.bytes.length, before.bytes.length);
  var changed = 0;
  for (var i = 0; i < before.bytes.length; i += 4) {
    if (where != null && !where((i ~/ 4) % before.width)) continue;
    for (var c = 0; c < 4; c++) {
      if (before.bytes[i + c] != after.bytes[i + c]) {
        changed++;
        break;
      }
    }
  }
  return changed;
}

void _setSurfaceSize(WidgetTester tester, Size size) {
  tester.view.devicePixelRatio = 1.0;
  tester.view.physicalSize = size;
}

class _ResumedLifecycle extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;

  void enter(AppLifecycleState next) => state = next;
}

class _FakeVoiceNotePlayer extends VoiceNotePlayerController {
  VoiceNotePlaybackState _state = const VoiceNotePlaybackState();

  @override
  VoiceNotePlaybackState get state => _state;

  double speed = 1;

  @override
  Future<void> loadLocal(
    String path, {
    required Duration fallbackDuration,
  }) async {
    _state = VoiceNotePlaybackState(duration: fallbackDuration);
    notifyListeners();
  }

  @override
  Future<void> loadRemote(
    String url, {
    required FutureOr<Map<String, String>> Function() headers,
    required Duration fallbackDuration,
  }) => loadLocal(url, fallbackDuration: fallbackDuration);

  @override
  Future<void> pause() async {
    _state = _state.copyWith(isPlaying: false);
    notifyListeners();
  }

  @override
  Future<void> seek(Duration position) async {
    _state = _state.copyWith(position: position);
    notifyListeners();
  }

  @override
  Future<void> setSpeed(double value) async => speed = value;

  @override
  Future<void> toggle() async {
    _state = _state.copyWith(isPlaying: !_state.isPlaying);
    notifyListeners();
  }
}

class _HeadersVoiceNotePlayer extends _FakeVoiceNotePlayer {
  FutureOr<Map<String, String>> Function()? headers;

  @override
  Future<void> loadRemote(
    String url, {
    required FutureOr<Map<String, String>> Function() headers,
    required Duration fallbackDuration,
  }) {
    this.headers = headers;
    return super.loadRemote(
      url,
      headers: headers,
      fallbackDuration: fallbackDuration,
    );
  }
}

class _FixedRelayConfig extends RelayConfigNotifier {
  _FixedRelayConfig(this.config);

  final RelayConfig config;

  @override
  RelayConfig build() => config;
}

/// A hosted relay whose cached assertion has expired, so only a fresh
/// request carries one.
class _ExpiredHostedRelayAuth extends HostedRelayAuth {
  _ExpiredHostedRelayAuth() : super(BuilderlabAccountClient(), enabled: false);

  @override
  Map<String, String>? cachedHeaders(RelayConfig config) => null;

  @override
  Future<Map<String, String>> headersForUrl(
    RelayConfig config,
    Uri url,
  ) async => {'Nostr-Federated-Identity': 'Bearer fresh-token'};
}

class _LoadingVoiceNotePlayer extends _FakeVoiceNotePlayer {
  @override
  VoiceNotePlaybackState get state =>
      const VoiceNotePlaybackState(isLoading: true, canCancelLoading: true);

  @override
  Future<void> loadRemote(
    String url, {
    required FutureOr<Map<String, String>> Function() headers,
    required Duration fallbackDuration,
  }) async {}
}

class _ReadyTransitionVoiceNotePlayer extends _LoadingVoiceNotePlayer {
  bool loading = true;
  @override
  VoiceNotePlaybackState get state => VoiceNotePlaybackState(
    isLoading: loading,
    canCancelLoading: loading,
    duration: const Duration(seconds: 3),
  );
  void finishLoading() {
    loading = false;
    notifyListeners();
  }
}

class _ToggleTrackingLoadingVoiceNotePlayer extends _LoadingVoiceNotePlayer {
  int toggleCount = 0;
  int pauseCount = 0;

  @override
  Future<void> toggle() async {
    toggleCount += 1;
  }

  @override
  Future<void> pause() async {
    pauseCount += 1;
  }
}

class _BufferingVoiceNotePlayer extends _FakeVoiceNotePlayer {
  int toggleCount = 0;

  @override
  VoiceNotePlaybackState get state => const VoiceNotePlaybackState(
    duration: Duration(seconds: 3),
    isPlaying: true,
    isLoading: true,
    canCancelLoading: true,
  );

  @override
  Future<void> loadRemote(
    String url, {
    required FutureOr<Map<String, String>> Function() headers,
    required Duration fallbackDuration,
  }) async {}

  @override
  Future<void> toggle() async {
    toggleCount += 1;
  }
}

class _HeldAudioPlayerBackend implements VoiceNoteAudioPlayerBackend {
  final positions = const Stream<Duration>.empty();
  final durations = const Stream<Duration?>.empty();
  final states = const Stream<audio.PlayerState>.empty();
  final pathLoad = Completer<Duration?>();

  @override
  Stream<Duration> get positionStream => positions;

  @override
  Stream<Duration?> get durationStream => durations;

  @override
  Stream<audio.PlayerState> get playerStateStream => states;

  @override
  bool get playing => false;

  @override
  Future<Duration?> setFilePath(String path) => pathLoad.future;

  @override
  Future<Duration?> setUrl(String url, {Map<String, String>? headers}) async =>
      null;

  @override
  Future<void> play() async {}

  @override
  Future<void> pause() async {}

  @override
  Future<void> cancelPendingLoad() async {}

  @override
  Future<void> seek(Duration position) async {}

  @override
  Future<void> setSpeed(double speed) async {}

  @override
  Future<void> dispose() async {}
}

class _NoopHttpClient extends http.BaseClient {
  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) {
    throw UnsupportedError('Local playback must not issue HTTP requests');
  }
}

class _RetryableVoiceNotePlayer extends _FakeVoiceNotePlayer {
  _RetryableVoiceNotePlayer() {
    _state = const VoiceNotePlaybackState(hasError: true);
  }

  int toggleCount = 0;

  @override
  Future<void> loadRemote(
    String url, {
    required FutureOr<Map<String, String>> Function() headers,
    required Duration fallbackDuration,
  }) async {}

  @override
  Future<void> toggle() async {
    toggleCount += 1;
    _state = _state.copyWith(hasError: false, isPlaying: true);
    notifyListeners();
  }
}

Finder _imagePreview(String imageUrl) {
  return find.byKey(ValueKey('message-media-image-preview:$imageUrl'));
}

Finder _imageViewerHeroMode() {
  return find.byKey(const ValueKey('message-media-image-viewer-hero-mode'));
}

Future<TransformationController> _openImageViewer(
  WidgetTester tester,
  String imageUrl,
) async {
  await tester.tap(_imagePreview(imageUrl));
  await tester.pumpAndSettle();

  final interactiveViewer = tester.widget<InteractiveViewer>(
    find.byType(InteractiveViewer),
  );
  final transformationController = interactiveViewer.transformationController;

  expect(transformationController, isNotNull);
  return transformationController!;
}

void _applyImageViewerTransform(
  TransformationController controller, {
  required double dx,
  required double dy,
  required double scale,
}) {
  controller.value = Matrix4.identity()
    ..translateByDouble(dx, dy, 0, 1)
    ..scaleByDouble(scale, scale, scale, 1);
}

bool _isImageViewerHeroEnabled(WidgetTester tester) {
  return tester.widget<HeroMode>(_imageViewerHeroMode()).enabled;
}

/// Whether any placeholder span in the tree contains a further placeholder.
///
/// This is the shape that renders as nothing on iOS: a token component's
/// `WidgetSpan` nested inside the `WidgetSpan` a link is already drawn in.
/// Each placeholder becomes its own paragraph, so a paragraph that both sits
/// under another paragraph's placeholder and holds a placeholder of its own is
/// the defect.
bool _hasNestedPlaceholder(WidgetTester tester) {
  for (final rich in tester.widgetList<RichText>(_anyRichText())) {
    var placeholders = 0;
    rich.text.visitChildren((span) {
      if (span is PlaceholderSpan) placeholders++;
      return true;
    });
    if (placeholders == 0) continue;
    // A paragraph holding a placeholder is fine on its own — the message body
    // does that for every link. It is only a defect when that paragraph is
    // itself inside another paragraph's placeholder.
    final ancestors = find.ancestor(
      of: find.byWidget(rich),
      matching: _anyRichText(),
    );
    if (ancestors.evaluate().isNotEmpty) return true;
  }
  return false;
}

/// Matches every `RichText` in the tree, including subclasses.
///
/// gpt_markdown renders body paragraphs through `BidiRichText`, a `RichText`
/// subclass. `find.byType` matches the exact runtime type only, so it silently
/// skips those paragraphs — an assertion that text is rendered then fails, and
/// an assertion that text is absent then passes for the wrong reason.
Finder _anyRichText() {
  return find.byWidgetPredicate(
    (widget) => widget is RichText,
    description: 'any RichText (including subclasses)',
  );
}

/// Extracts all plain text from all RichText widgets in the tree.
String _allRichText(WidgetTester tester) {
  final richTexts = tester.widgetList<RichText>(_anyRichText());
  return richTexts.map((rt) => rt.text.toPlainText()).join('\n');
}

/// Finds a RichText widget whose plain text contains [text].
Finder _findRich(String text) {
  return find.byWidgetPredicate(
    (widget) => widget is RichText && widget.text.toPlainText().contains(text),
    description: 'RichText containing "$text"',
  );
}

/// Checks that the given text appears as bold (fontWeight >= w600) in some
/// TextSpan within any RichText widget.
bool _hasBoldSpan(WidgetTester tester, String text) {
  for (final rt in tester.widgetList<RichText>(_anyRichText())) {
    if (_spanHasStyle(
      rt.text,
      text,
      (s) =>
          s.fontWeight != null && s.fontWeight!.value >= FontWeight.w600.value,
    )) {
      return true;
    }
  }
  return false;
}

bool _hasItalicSpan(WidgetTester tester, String text) {
  for (final rt in tester.widgetList<RichText>(_anyRichText())) {
    if (_spanHasStyle(rt.text, text, (s) => s.fontStyle == FontStyle.italic)) {
      return true;
    }
  }
  return false;
}

bool _hasStrikethroughSpan(WidgetTester tester, String text) {
  for (final rt in tester.widgetList<RichText>(_anyRichText())) {
    if (_spanHasStyle(
      rt.text,
      text,
      (s) => s.decoration == TextDecoration.lineThrough,
    )) {
      return true;
    }
  }
  return false;
}

bool _spanHasStyle(
  InlineSpan root,
  String text,
  bool Function(TextStyle) check,
) {
  bool visit(InlineSpan span, TextStyle? inheritedStyle) {
    if (span is! TextSpan) return false;
    final effectiveStyle = inheritedStyle?.merge(span.style) ?? span.style;
    if (span.text != null &&
        span.text!.contains(text) &&
        effectiveStyle != null &&
        check(effectiveStyle)) {
      return true;
    }
    for (final child in span.children ?? const <InlineSpan>[]) {
      if (visit(child, effectiveStyle)) return true;
    }
    return false;
  }

  return visit(root, null);
}

class _TestChannelsNotifier extends ChannelsNotifier {
  _TestChannelsNotifier(this.channels);

  final Future<List<Channel>> channels;

  @override
  Future<List<Channel>> build() => channels;
}

void main() {
  carouselPreviewTests();
  stackJourneyTests();
  bubbleContentTests();
  editedMarkerTests();
  test('wide voice-note waveforms distribute bars across their full width', () {
    const width = 320.0;
    const sampleCount = 48;
    final layout = voiceNoteWaveformBarLayout(
      width: width,
      sampleCount: sampleCount,
    );

    expect(layout.barWidth, 3);
    expect(
      (layout.barWidth * sampleCount) + (layout.gap * (sampleCount - 1)),
      closeTo(width, 0.001),
    );
  });

  testWidgets('voice-note waveform semantics seek within bounded steps', (
    tester,
  ) async {
    final progress = ValueNotifier(0.0);
    addTearDown(progress.dispose);
    await tester.pumpWidget(
      MaterialApp(
        home: ValueListenableBuilder<double>(
          valueListenable: progress,
          builder: (context, value, _) => VoiceNoteWaveform(
            samples: const [0.2, 0.8],
            progress: value,
            onSeek: (next) => progress.value = next,
          ),
        ),
      ),
    );

    final semantics = tester.getSemantics(
      find.bySemanticsLabel('Voice note waveform'),
    );
    expect(semantics.value, '0 percent');
    semantics.owner!.performAction(semantics.id, SemanticsAction.increase);
    await tester.pump();
    expect(
      tester.getSemantics(find.bySemanticsLabel('Voice note waveform')).value,
      '10 percent',
    );

    progress.value = 0.5;
    await tester.pump();
    final middle = tester.getSemantics(
      find.bySemanticsLabel('Voice note waveform'),
    );
    middle.owner!.performAction(middle.id, SemanticsAction.decrease);
    await tester.pump();
    expect(
      tester.getSemantics(find.bySemanticsLabel('Voice note waveform')).value,
      '40 percent',
    );

    progress.value = 1;
    await tester.pump();
    final end = tester.getSemantics(
      find.bySemanticsLabel('Voice note waveform'),
    );
    end.owner!.performAction(end.id, SemanticsAction.increase);
    await tester.pump();
    expect(
      tester.getSemantics(find.bySemanticsLabel('Voice note waveform')).value,
      '100 percent',
    );
  });

  group('MessageContent', () {
    testWidgets('renders backslash escapes as the escaped character', (
      tester,
    ) async {
      final semantics = tester.ensureSemantics();
      String visible() => [
        for (final element in find.byType(RichText).evaluate())
          (element.widget as RichText).text.toPlainText(),
      ].join('|');

      for (final (content, shown) in [
        (r'plain \# \* \_ \\ end', r'plain # * _ \ end'),
        // Escaped mention and channel sigils stay text, not pills.
        (r'hi \@Alice there', 'hi @Alice there'),
        (r'hi \#general there', 'hi #general there'),
        // Authored stand-in characters stay themselves and don't stop
        // escapes.
        ('\uE0A0\uE0A1 \uE0A0 \\@Alice', '\uE0A0\uE0A1 \uE0A0 @Alice'),
        (r'**bold \#x** \[not math\](y)', '[not math](y)'),
        (r'[\#buzz-mobile](https://example.com/x)', '#buzz-mobile'),
        (
          r'[\#buzz-mobile](buzz://channel/9f18f3c6-b5e5-453d-b36d-65487913be0b)',
          '#buzz-mobile',
        ),
        ('```\nx \\# y\n```', r'x \# y'),
        (r'code `a\#b`', r'a\#b'),
        (r'\`literal\` then `a\#b`', '`literal` then '),
        // Authored stand-in characters are not mistaken for escapes.
        ('\uFF0A \u2060\uFF0A \\#', '\uFF0A \u2060\uFF0A #'),
        ('~~~\nx \\# y\n~~~', r'x \# y'),
        // A fence that never closes is still code inside a quote or list.
        ('> ```sh\n> echo \\#x', r'echo \#x'),
        ('- item\n\n      ```\n      echo \\#x', r'echo \#x'),
        // A fence closes only at the quote depth it opened at.
        ('```md\n> ```\necho \\#g\n```', r'echo \#g'),
        ('> ```sh\n> x\n\n```\necho \\#g\n```', r'echo \#g'),
        // A quoted fence ends with its quote, so later prose is parsed.
        ('> ```sh\n> echo x\n\nplain \\#text', 'plain #text'),
        // An unclosed run ends with its paragraph, so later code stays code.
        ('x ``` y\n- ``` p ```\n- q ``` \\[r\\] ``` s', r'\[r\]'),
        // A strike that spans a line break still decodes its escapes.
        ('~~a\nb \\#c~~', 'b #c'),
        // A bare link's trailing backslash stays outside the link.
        (r'see https://example.com/a\', 'see '),
        (r'in buzz://channel/9f18f3c6-b5e5-453d-b36d-65487913be0b.\', r'.\'),
        (r'*https://example.com/a\**', '*'),
        (r'see \<https://example.com/b>', 'see <'),
        (r'see \https://example.com/c', r'see \'),
        (r'see <https://example.com/a\>', r'https://example.com/a\'),
        (
          '![shot \\#1](https://example.com/a.png)\n'
              '![shot \\#2](https://example.com/b.png)',
          null,
        ),
      ]) {
        for (final bubble in [false, true]) {
          await tester.pumpWidget(
            _testable(
              MessageContent(
                content: content,
                bubble: bubble,
                mentionNames: const {'pk1': 'Alice'},
                channelNames: const {'general': 'general-id'},
              ),
            ),
          );
          final reason = '$content (bubble: $bubble) showed ${visible()}';
          if (shown != null) {
            expect(
              find.textContaining(shown, findRichText: true),
              findsWidgets,
              reason: reason,
            );
          }
          // No stand-in or leaked link syntax reaches text or semantics.
          if (content.contains('\u2060')) continue;
          expect(
            find.textContaining(
              RegExp('\u2060|\\]\\(http'),
              findRichText: true,
            ),
            findsNothing,
            reason: reason,
          );
          expect(
            find.bySemanticsLabel(RegExp('\u2060')),
            findsNothing,
            reason: reason,
          );
        }
      }
      // Gallery labels drop their escapes too.
      expect(find.bySemanticsLabel(RegExp(r'shot #1')), findsWidgets);
      semantics.dispose();
    });

    testWidgets('a quote opening with an alert marker stays a quote', (
      tester,
    ) async {
      await tester.pumpWidget(
        _testable(const MessageContent(content: '> [!NOTE]\n> Builds run.')),
      );
      expect(find.textContaining('[!NOTE]', findRichText: true), findsWidgets);
    });

    testWidgets('a table typed under its caption renders as a table', (
      tester,
    ) async {
      Finder pipes() => find.textContaining('|', findRichText: true);
      for (final (content, table) in [
        ('**Sizes:**\n| Folder | Size |\n|---|---|\n| `~/a` | 9 GB |', true),
        ('Sizes:\n\n| Folder | Size |\n|---|---|\n| a | 9 GB |', true),
        // As in GFM, a delimiter row with a different cell count does not
        // open a table.
        ('Sizes:\n| Folder | Size | Note |\n|---|---|\n| a | 9 GB |', false),
        ('```\nSizes:\n| Folder | Size |\n|---|---|\n```', false),
      ]) {
        await tester.pumpWidget(_testable(MessageContent(content: content)));
        expect(pipes(), table ? findsNothing : findsWidgets, reason: content);
        expect(
          find.textContaining('Folder', findRichText: true),
          findsWidgets,
          reason: content,
        );
      }
    });

    testWidgets('forwards text alignment to markdown rendering', (
      tester,
    ) async {
      await tester.pumpWidget(
        _testable(
          const MessageContent(
            content: 'Centered status',
            textAlign: TextAlign.center,
          ),
        ),
      );

      expect(
        tester.widget<GptMarkdown>(find.byType(GptMarkdown)).textAlign,
        TextAlign.center,
      );
    });

    testWidgets('opens local file links through an authenticated download', (
      tester,
    ) async {
      const url = 'https://relay.example/media/report.pdf';
      String? openedUrl;
      Map<String, String>? openedHeaders;
      String? openedFilename;
      final auth = MediaGetAuthService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
      );

      // An inline link, reference links, whose definitions must keep their
      // destination as written, and destinations holding text a mention or
      // channel pattern would match.
      for (final (content, url) in [
        ('[report.pdf]($url)', url),
        ('See [report.pdf]\n\n[report.pdf]: $url', url),
        ('See [report.pdf][r]\n\n[r]: $url "Report"', url),
        ('[report.pdf]($url?u=@Alice)', '$url?u=@Alice'),
        ('[report.pdf]($url?c=#general)', '$url?c=#general'),
        ('See <$url?u=@Alice> or [report.pdf]($url?u=@Alice)', '$url?u=@Alice'),
      ]) {
        openedUrl = null;
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: content,
              mentionNames: const {'pk1': 'Alice'},
              channelNames: const {'general': 'general-id'},
            ),
            overrides: [
              mediaGetAuthServiceProvider.overrideWithValue(auth),
              openDownloadedFileProvider.overrideWithValue((
                url,
                headers,
                filename,
              ) async {
                openedUrl = url;
                openedHeaders = headers;
                openedFilename = filename;
              }),
            ],
          ),
        );

        await tester.tapAt(linkCenter(tester, 'report.pdf'));
        await tester.pump();

        expect(openedUrl, url, reason: content);
        expect(openedFilename, 'report.pdf');
        expect(openedHeaders?['Authorization'], startsWith('Nostr '));
      }
    });

    testWidgets('opens attachments under the imeta filename, not the link text', (
      tester,
    ) async {
      const url = 'https://relay.example/media/sha256.pdf';
      String? openedFilename;
      final auth = MediaGetAuthService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
      );

      await tester.pumpWidget(
        _testable(
          const MessageContent(
            content: '[Quarterly report]($url)',
            tags: [
              ['imeta', 'url $url', 'filename q3-report.pdf'],
            ],
          ),
          overrides: [
            mediaGetAuthServiceProvider.overrideWithValue(auth),
            openDownloadedFileProvider.overrideWithValue((
              url,
              headers,
              filename,
            ) async {
              openedFilename = filename;
            }),
          ],
        ),
      );

      await tester.tapAt(linkCenter(tester, 'Quarterly report'));
      await tester.pump();

      expect(openedFilename, 'q3-report.pdf');
    });

    testWidgets('a link nothing can open offers only copy and share', (
      tester,
    ) async {
      await tester.pumpWidget(
        _testable(
          const MessageContent(
            content: 'Write to [support](mailto:support@example.com)',
          ),
        ),
      );
      await tester.longPressAt(linkCenter(tester, 'support'));
      await tester.pumpAndSettle();
      expect(find.text('mailto:support@example.com'), findsOneWidget);
      expect(find.text('Copy link'), findsOneWidget);
      expect(find.text('Share link'), findsOneWidget);
      expect(find.text('Open link'), findsNothing);
    });

    testWidgets('tapping a link nothing can open shows its actions', (
      tester,
    ) async {
      final semantics = tester.ensureSemantics();
      await tester.pumpWidget(
        _testable(
          const MessageContent(
            content: 'Write to [support](mailto:support@example.com)',
          ),
        ),
      );
      await tester.tapAt(linkCenter(tester, 'support'));
      await tester.pumpAndSettle();
      expect(find.text('Copy link'), findsOneWidget);
      expect(find.text('Share link'), findsOneWidget);
      expect(find.text('Open link'), findsNothing);

      // A screen reader's activate reaches the same actions.
      await tester.drag(find.text('Copy link'), const Offset(0, 500));
      await tester.pumpAndSettle();
      expect(find.text('Copy link'), findsNothing);
      tester.semantics.tap(find.semantics.byLabel('support'));
      await tester.pumpAndSettle();
      expect(find.text('Copy link'), findsOneWidget);
      semantics.dispose();
    });

    for (final (platform, label) in [
      (TargetPlatform.iOS, 'report'),
      (TargetPlatform.android, 'report'),
      (TargetPlatform.iOS, '`report`'),
      (TargetPlatform.android, '`report`'),
    ]) {
      testWidgets('holding $label opens link actions on ${platform.name}', (
        tester,
      ) async {
        debugDefaultTargetPlatformOverride = platform;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);
        const url = 'https://relay.example/media/report.pdf';
        final opened = <String>[];
        final clipboard = <String>[];
        var messageMenus = 0;
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          SystemChannels.platform,
          (call) async {
            if (call.method == 'Clipboard.setData') {
              clipboard.add((call.arguments as Map)['text'] as String);
            }
            return null;
          },
        );
        addTearDown(
          () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            SystemChannels.platform,
            null,
          ),
        );
        final auth = MediaGetAuthService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
        );

        await tester.pumpWidget(
          _testable(
            MessageLongPressInkWell(
              onLongPress: (_) => messageMenus++,
              child: MessageContent(
                content: 'See the [$label]($url) before standup',
              ),
            ),
            overrides: [
              mediaGetAuthServiceProvider.overrideWithValue(auth),
              openDownloadedFileProvider.overrideWithValue(
                (url, headers, filename) async => opened.add(url),
              ),
            ],
          ),
        );

        // A hold on the surrounding text still opens the message menu.
        await tester.longPressAt(textCenter(tester, 'standup'));
        await tester.pumpAndSettle();
        expect(messageMenus, 1);
        expect(find.text('Copy link'), findsNothing);

        // A finger that slides off the link before the hold is up scrolls:
        // no link actions, no message menu and nothing opened.
        final press = await tester.startGesture(textCenter(tester, 'report'));
        await press.moveBy(const Offset(0, 40));
        await tester.pump(const Duration(seconds: 1));
        await press.up();
        await tester.pumpAndSettle();
        expect(find.text('Copy link'), findsNothing);
        expect(messageMenus, 1);
        expect(opened, isEmpty);

        // A hold on the link opens its own actions instead.
        await tester.longPressAt(textCenter(tester, 'report'));
        await tester.pumpAndSettle();
        expect(messageMenus, 1);
        expect(find.text(url), findsOneWidget);
        expect(find.text('Share link'), findsOneWidget);

        await tester.tap(find.text('Copy link'));
        await tester.pumpAndSettle();
        expect(clipboard, [url]);
        expect(find.text('Copy link'), findsNothing);

        await tester.longPressAt(textCenter(tester, 'report'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Open link'));
        await tester.pumpAndSettle();
        expect(opened, [url]);

        // An ordinary tap still opens the link directly.
        await tester.tapAt(textCenter(tester, 'report'));
        await tester.pumpAndSettle();
        expect(opened, [url, url]);
        expect(messageMenus, 1);

        // A short landscape sheet still reaches every action.
        _setSurfaceSize(tester, const Size(640, 260));
        addTearDown(tester.view.reset);
        await tester.pumpAndSettle();
        await tester.longPressAt(textCenter(tester, 'report'));
        await tester.pumpAndSettle();
        await tester.ensureVisible(find.text('Share link'));
        await tester.pumpAndSettle();
        expect(find.text('Share link').hitTestable(), findsOneWidget);
        debugDefaultTargetPlatformOverride = null;
      });
    }

    testWidgets('removing a link during a hold cancels its actions', (
      tester,
    ) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      final content = ValueNotifier('See [report](https://example.com/report)');
      addTearDown(content.dispose);
      await tester.pumpWidget(
        _testable(
          ValueListenableBuilder<String>(
            valueListenable: content,
            builder: (context, value, child) => MessageContent(content: value),
          ),
        ),
      );
      final press = await tester.startGesture(textCenter(tester, 'report'));
      await tester.pump(const Duration(milliseconds: 150));
      content.value = 'The report was removed';
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 600));
      await press.up();
      expect(tester.takeException(), isNull);
      expect(find.text('Copy link'), findsNothing);
      debugDefaultTargetPlatformOverride = null;
    });

    testWidgets('pressing a text link tints it until the finger lifts', (
      tester,
    ) async {
      await tester.pumpWidget(
        _testable(
          const MessageContent(
            content: 'See [report](https://example.com/report) now',
          ),
        ),
      );
      RenderObject content() =>
          tester.renderObject(find.byType(MessageContent));
      expect(content(), isNot(paints..rrect()));

      final press = await tester.startGesture(textCenter(tester, 'report'));
      await tester.pump();
      expect(content(), paints..rrect());

      // A finger that slides off scrolls, which clears the tint too.
      await press.moveBy(const Offset(0, 40));
      await tester.pump();
      expect(content(), isNot(paints..rrect()));
      await press.up();

      final tap = await tester.startGesture(textCenter(tester, 'report'));
      await tester.pump();
      expect(content(), paints..rrect());
      await tap.up();
      await tester.pump();
      expect(content(), isNot(paints..rrect()));

      // Lifting a second finger keeps the first finger's tint.
      final primary = await tester.startGesture(
        textCenter(tester, 'report'),
        pointer: 21,
      );
      final secondary = await tester.startGesture(
        textCenter(tester, 'report'),
        pointer: 22,
      );
      await secondary.up();
      await tester.pump();
      expect(content(), paints..rrect());
      await primary.cancel();
      await tester.pump();
      expect(content(), isNot(paints..rrect()));

      // Removing a message while its link is pressed cleans up safely.
      final removed = await tester.startGesture(textCenter(tester, 'report'));
      await tester.pump();
      expect(content(), paints..rrect());
      await tester.pumpWidget(_testable(const SizedBox()));
      await tester.pump(const Duration(seconds: 1));
      await removed.up();
      expect(tester.takeException(), isNull);
    });

    testWidgets(
      'a pressed link in a scrolled table tints only inside the table',
      (tester) async {
        _mockConnectivity(tester);
        _setSurfaceSize(tester, const Size(400, 300));
        addTearDown(tester.view.reset);
        final capture = GlobalKey();
        await tester.pumpWidget(
          _testable(
            RepaintBoundary(
              key: capture,
              child: const Padding(
                padding: EdgeInsets.symmetric(horizontal: 100),
                child: MessageContent(
                  content:
                      '| Link |\n| --- |\n| [abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz](https://example.com) |',
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        final paragraph = tester.renderObject<RenderParagraph>(
          findLinkParagraph(
            'abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz',
          ),
        );
        final point = paragraph.localToGlobal(const Offset(10, 10));
        final before = await _capturePixels(tester, capture);
        final press = await tester.startGesture(point);
        await tester.pump();
        final after = await _capturePixels(tester, capture);
        await press.cancel();
        await tester.pump();
        expect(
          _changedPixels(before, after, where: (x) => x < 300),
          greaterThan(0),
          reason: 'The link is tinted inside the table viewport',
        );
        expect(
          _changedPixels(before, after, where: (x) => x >= 300),
          0,
          reason: 'Nothing is tinted beyond the table viewport',
        );
      },
    );

    for (final (name, content, bubble) in [
      ('inline code', 'See [`report`](https://example.com) now', false),
      (
        'inline code in a bubble',
        'See [`report`](https://example.com) now',
        true,
      ),
      (
        'a table header',
        '| [report](https://example.com) |\n| --- |\n| a value |',
        false,
      ),
    ]) {
      testWidgets('a pressed link in $name shows its tint', (tester) async {
        _mockConnectivity(tester);
        final capture = GlobalKey();
        await tester.pumpWidget(
          _testable(
            RepaintBoundary(
              key: capture,
              child: Align(
                alignment: Alignment.topLeft,
                child: MessageContent(content: content, bubble: bubble),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        final before = await _capturePixels(tester, capture);
        final press = await tester.startGesture(textCenter(tester, 'report'));
        await tester.pump();
        final after = await _capturePixels(tester, capture);
        await press.cancel();
        await tester.pump();
        // A tint hidden under the background changes only a few edge pixels.
        expect(_changedPixels(before, after), greaterThan(100));
      });
    }

    testWidgets('a second finger does not restart a link hold', (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      var messageMenus = 0;
      await tester.pumpWidget(
        _testable(
          MessageLongPressInkWell(
            onLongPress: (_) => messageMenus++,
            child: const MessageContent(
              content: 'See [report](https://example.com/report) now',
            ),
          ),
        ),
      );
      final point = textCenter(tester, 'report');
      final first = await tester.startGesture(point, pointer: 1);
      await tester.pump(const Duration(milliseconds: 200));
      final second = await tester.startGesture(
        point + const Offset(1, 0),
        pointer: 2,
      );
      await tester.pump(const Duration(milliseconds: 100));
      await second.up();
      await tester.pump(const Duration(milliseconds: 250));
      await first.up();
      await tester.pumpAndSettle();
      expect(messageMenus, 0);
      expect(find.text('Copy link'), findsOneWidget);
      debugDefaultTargetPlatformOverride = null;
    });

    test('buildImageViewerRoute uses modal-style page route builder', () {
      final route = buildImageViewerRoute(
        imageUrl: 'https://example.com/media/image.png',
        heroTag: Object(),
      );

      expect(route, isA<PageRouteBuilder<void>>());
      expect(route.transitionDuration, const Duration(milliseconds: 260));
      expect(
        route.reverseTransitionDuration,
        const Duration(milliseconds: 170),
      );
    });

    test('buildImageViewerRoute disables motion when requested', () {
      final route = buildImageViewerRoute(
        imageUrl: 'https://example.com/media/image.png',
        heroTag: Object(),
        disableAnimations: true,
      );

      expect(route.transitionDuration, Duration.zero);
      expect(route.reverseTransitionDuration, Duration.zero);
    });

    group('plain text', () {
      testWidgets('renders simple text', (tester) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: 'Hello world')),
        );

        expect(_findRich('Hello world'), findsOneWidget);
      });

      testWidgets('renders empty content', (tester) async {
        await tester.pumpWidget(_testable(const MessageContent(content: '')));

        // Should not crash.
        expect(find.byType(MessageContent), findsOneWidget);
      });
    });

    group('custom emoji', () {
      testWidgets('renders tagged custom emoji as inline image', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Narf :shipit:',
              tags: [
                ['emoji', 'shipit', 'https://relay.example/shipit.png'],
              ],
            ),
          ),
        );

        expect(find.byType(Image), findsOneWidget);
        final image = tester.widget<Image>(find.byType(Image));
        expect(image.semanticLabel, ':shipit:');
        expect(_allRichText(tester), contains('Narf'));
        expect(_allRichText(tester), isNot(contains(':shipit:')));
      });

      testWidgets('leaves untagged custom emoji shortcode as text', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: 'Missing :shipit:')),
        );

        expect(find.byType(Image), findsNothing);
        expect(_allRichText(tester), contains(':shipit:'));
      });
    });

    group('emoji-only bodies', () {
      /// Font size the body text actually rendered at.
      ///
      /// gpt_markdown resolves the style onto the spans rather than the root
      /// RichText, which keeps the ambient 14px — so read the span carrying the
      /// text, not the root.
      double bodyFontSize(WidgetTester tester, String text) {
        final richText = tester.widget<RichText>(_findRich(text).first);
        double? size;
        richText.text.visitChildren((span) {
          if (span is TextSpan && (span.text ?? '').contains(text)) {
            size ??= span.style?.fontSize;
          }
          return size == null;
        });
        return size ?? richText.text.style!.fontSize!;
      }

      testWidgets('an all-emoji body renders larger, like desktop', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: '\u{1F389}', scaleEmojiOnly: true),
          ),
        );

        expect(bodyFontSize(tester, '\u{1F389}'), kEmojiOnlyFontSize);
      });

      testWidgets('one word alongside the emoji keeps body size', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'ship it \u{1F389}',
              scaleEmojiOnly: true,
            ),
          ),
        );

        expect(bodyFontSize(tester, 'ship it'), lessThan(kEmojiOnlyFontSize));
      });

      testWidgets('the scale is opt-in, so previews are unaffected', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: '\u{1F389}')),
        );

        expect(bodyFontSize(tester, '\u{1F389}'), lessThan(kEmojiOnlyFontSize));
      });

      testWidgets('a tagged custom emoji alone scales its image too', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: ':shipit:',
              scaleEmojiOnly: true,
              tags: [
                ['emoji', 'shipit', 'https://relay.example/shipit.png'],
              ],
            ),
          ),
        );

        final image = tester.widget<Image>(find.byType(Image));
        expect(image.height, kEmojiOnlyCustomEmojiSize);
      });

      testWidgets('an unresolvable shortcode stays body size', (tester) async {
        // Without a matching emoji tag it renders as literal text, so scaling it
        // would blow up a `:word:` that was never emoji at all.
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: ':shipit:', scaleEmojiOnly: true),
          ),
        );

        expect(bodyFontSize(tester, ':shipit:'), lessThan(kEmojiOnlyFontSize));
      });
    });

    group('inline formatting', () {
      testWidgets('renders bold text', (tester) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: 'This is **bold** text')),
        );

        final allText = _allRichText(tester);
        expect(allText, contains('bold'));
        expect(allText, isNot(contains('**')));
        expect(_hasBoldSpan(tester, 'bold'), isTrue);
      });

      testWidgets('renders italic text', (tester) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: 'This is *italic* text')),
        );

        final allText = _allRichText(tester);
        expect(allText, contains('italic'));
        expect(_hasItalicSpan(tester, 'italic'), isTrue);
      });

      testWidgets('renders strikethrough text', (tester) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: 'This is ~~struck~~ text')),
        );

        final allText = _allRichText(tester);
        expect(allText, contains('struck'));
        expect(allText, isNot(contains('~~')));
        expect(_hasStrikethroughSpan(tester, 'struck'), isTrue);
      });

      testWidgets('renders inline code', (tester) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: 'Use `flutter test` to run')),
        );

        // Inline code is rendered inside a styled span.
        expect(_findRich('flutter test'), findsWidgets);
      });

      testWidgets('renders markdown link', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: 'Check [Buzz](https://example.com)'),
          ),
        );

        final allText = _allRichText(tester);
        expect(allText, contains('Buzz'));
        // Should not show raw markdown syntax.
        expect(allText, isNot(contains('[Buzz]')));
        expect(allText, isNot(contains('(https://example.com)')));
      });

      testWidgets('renders and routes a buzz message link', (tester) async {
        const url =
            'buzz://message?channel=580ca78b-9dae-46f3-8854-bd671853ba32&id=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&thread=dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd';

        await tester.pumpWidget(
          _testable(const MessageContent(content: '[Open message]($url)')),
        );

        expect(find.text('Open message'), findsOneWidget);
        await tester.tap(find.text('Open message'));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const MessageDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
            messageId:
                'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
            threadRootId:
                'dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd',
          ),
        );
      });

      testWidgets('renders and routes bare Buzz message links', (tester) async {
        const url =
            'buzz://message?channel=580ca78b-9dae-46f3-8854-bd671853ba32&id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';

        await tester.pumpWidget(
          _testable(const MessageContent(content: 'See $url now')),
        );

        expect(find.byKey(ValueKey('buzz-link-chip:$url')), findsOneWidget);
        await tester.tap(find.byKey(ValueKey('buzz-link-chip:$url')));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const MessageDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
            messageId:
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          ),
        );
      });

      testWidgets('keeps Markdown delimiters outside bare Buzz links', (
        tester,
      ) async {
        const url =
            'buzz://message?channel=580ca78b-9dae-46f3-8854-bd671853ba32&id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';

        await tester.pumpWidget(
          _testable(const MessageContent(content: '**$url**. and _${url}_')),
        );

        expect(find.byKey(ValueKey('buzz-link-chip:$url')), findsNWidgets(2));

        await tester.tap(find.byKey(ValueKey('buzz-link-chip:$url')).first);
        await tester.pump();
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const MessageDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
            messageId:
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          ),
        );
      });

      testWidgets('keeps non-adjacent Markdown delimiters outside links', (
        tester,
      ) async {
        const url =
            'buzz://message?channel=580ca78b-9dae-46f3-8854-bd671853ba32&id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content:
                  '*join $url* and **open $url** and '
                  '~~visit $url~~ and **_${url}_**.',
            ),
          ),
        );

        expect(find.byKey(ValueKey('buzz-link-chip:$url')), findsNWidgets(4));
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        for (final link
            in find.byKey(ValueKey('buzz-link-chip:$url')).evaluate()) {
          await tester.tap(find.byWidget(link.widget));
          await tester.pump();
          expect(
            container.read(pendingDeepLinkProvider),
            const MessageDeepLink(
              channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
              messageId:
                  'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            ),
          );
          container.read(pendingDeepLinkProvider.notifier).state = null;
        }
      });

      testWidgets('excludes sentence punctuation from bare Buzz links', (
        tester,
      ) async {
        const messageUrl =
            'buzz://message?channel=580ca78b-9dae-46f3-8854-bd671853ba32&id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
        const joinUrl =
            'buzz://join?relay=wss%3A%2F%2Frelay.example.com&code=invite-1';

        await tester.pumpWidget(
          _testable(
            const MessageContent(content: 'See $messageUrl. Then $joinUrl!'),
          ),
        );

        expect(
          find.byKey(ValueKey('buzz-link-chip:$messageUrl')),
          findsOneWidget,
        );
        expect(findLinkParagraph(joinUrl), findsOneWidget);
        // The message link is a chip; the join link is text in the sentence.
        expect(_allRichText(tester), contains('See \u{FFFC}. Then $joinUrl!'));

        await tester.tap(find.byKey(ValueKey('buzz-link-chip:$messageUrl')));
        await tester.pump();
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const MessageDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
            messageId:
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          ),
        );

        container.read(pendingDeepLinkProvider.notifier).consume();
        await tester.tapAt(linkCenter(tester, joinUrl));
        await tester.pump();
        expect(
          container.read(pendingDeepLinkProvider),
          const InviteDeepLink(
            relayUrl: 'wss://relay.example.com',
            code: 'invite-1',
          ),
        );
      });

      testWidgets('renders and routes autolinked Buzz thread links', (
        tester,
      ) async {
        const url =
            'buzz://message?channel=580ca78b-9dae-46f3-8854-bd671853ba32&id=cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc&thread=dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd';

        await tester.pumpWidget(
          _testable(const MessageContent(content: '<$url>')),
        );

        expect(find.byKey(ValueKey('buzz-link-chip:$url')), findsOneWidget);
        await tester.tap(find.byKey(ValueKey('buzz-link-chip:$url')));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const MessageDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
            messageId:
                'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
            threadRootId:
                'dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd',
          ),
        );
      });

      testWidgets('renders and routes bare Buzz join links', (tester) async {
        const url =
            'buzz://join?relay=wss%3A%2F%2Frelay.example.com&code=invite-1';

        await tester.pumpWidget(
          _testable(const MessageContent(content: 'Join with $url')),
        );

        expect(findLinkParagraph(url), findsOneWidget);
        await tester.tapAt(linkCenter(tester, url));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const InviteDeepLink(
            relayUrl: 'wss://relay.example.com',
            code: 'invite-1',
          ),
        );
      });

      testWidgets('renders and routes bare Buzz channel links', (tester) async {
        const url = 'buzz://channel/580ca78b-9dae-46f3-8854-bd671853ba32';

        await tester.pumpWidget(
          _testable(const MessageContent(content: 'See $url now')),
        );

        expect(find.byKey(ValueKey('buzz-link-chip:$url')), findsOneWidget);
        await tester.tap(find.byKey(ValueKey('buzz-link-chip:$url')));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const ChannelDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
          ),
        );
      });

      testWidgets('renders and routes labeled Buzz channel links', (
        tester,
      ) async {
        const url = 'buzz://channel/580ca78b-9dae-46f3-8854-bd671853ba32';

        await tester.pumpWidget(
          _testable(const MessageContent(content: '[Open channel]($url)')),
        );

        await tester.tap(find.text('Open channel'));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const ChannelDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
          ),
        );
      });

      testWidgets('routes rendered Buzz channel links through callback', (
        tester,
      ) async {
        const channelId = '580ca78b-9dae-46f3-8854-bd671853ba32';
        const url = 'buzz://channel/$channelId';
        String? tappedChannelId;

        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: '[Open channel]($url)',
              onChannelTap: (id) => tappedChannelId = id,
            ),
          ),
        );

        await tester.tap(find.text('Open channel'));
        await tester.pump();

        expect(tappedChannelId, channelId);
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(container.read(pendingDeepLinkProvider), isNull);
      });

      testWidgets('renders and routes autolinked Buzz channel links', (
        tester,
      ) async {
        const url = 'buzz://channel/580ca78b-9dae-46f3-8854-bd671853ba32';

        await tester.pumpWidget(
          _testable(const MessageContent(content: '<$url>')),
        );

        await tester.tap(find.byKey(ValueKey('buzz-link-chip:$url')));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const ChannelDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
          ),
        );
      });

      testWidgets('leaves malformed Buzz channel forms as plain text', (
        tester,
      ) async {
        const url =
            'buzz://channel?channel=580ca78b-9dae-46f3-8854-bd671853ba32';

        await tester.pumpWidget(
          _testable(const MessageContent(content: 'See $url now')),
        );

        expect(find.text(url), findsNothing);
        expect(_allRichText(tester), contains(url));
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(container.read(pendingDeepLinkProvider), isNull);
      });

      testWidgets('a long link label wraps with its sentence', (tester) async {
        _setSurfaceSize(tester, const Size(320, 600));
        addTearDown(tester.view.reset);
        const label = 'the release checklist for the next mobile build';
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Heads up: [$label](https://example.com/c) is ready',
            ),
          ),
        );

        // One paragraph, so the label breaks mid-label and "is ready"
        // continues on the line where the label ends.
        final paragraph = tester.renderObject<RenderParagraph>(
          findLinkParagraph(label),
        );
        expect(paragraph.text.toPlainText(), 'Heads up: $label is ready');
        final start = 'Heads up: '.length;
        final labelBoxes = paragraph.getBoxesForSelection(
          TextSelection(baseOffset: start, extentOffset: start + label.length),
        );
        final after = paragraph
            .getBoxesForSelection(
              TextSelection(
                baseOffset: start + label.length + 1,
                extentOffset: start + label.length + 3,
              ),
            )
            .first;
        expect(labelBoxes.length, greaterThan(1));
        expect(after.top, labelBoxes.last.top);
      });

      testWidgets('renders bare URL as link', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: 'Visit https://example.com today'),
          ),
        );

        // The URL is drawn as link text in the sentence.
        expect(
          linkStyle(tester, 'https://example.com')?.decoration,
          TextDecoration.underline,
        );
        expect(
          _allRichText(tester),
          contains('Visit https://example.com today'),
        );
      });
    });

    group('code blocks', () {
      testWidgets('renders fenced code block', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: 'Before\n```\ncode here\n```\nAfter'),
          ),
        );

        expect(_findRich('code here'), findsWidgets);
        expect(_findRich('Before'), findsWidgets);
        expect(_findRich('After'), findsWidgets);
      });

      testWidgets('renders code block with language tag', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: '```dart\nvoid main() {}\n```'),
          ),
        );

        expect(_findRich('void main() {}'), findsWidgets);
        expect(find.text('dart'), findsOneWidget);

        // The copy button floats over the code, as on desktop, instead of
        // reserving a column: the scroller spans the block inside its border.
        final scroller = find.byType(SingleChildScrollView).last;
        final block = find
            .ancestor(of: scroller, matching: find.byType(Container))
            .first;
        expect(tester.getSize(scroller).width, tester.getSize(block).width - 2);
        expect(
          tester.getRect(find.byIcon(BuzzIcons.copy)).right,
          lessThan(tester.getRect(scroller).right),
        );
      });
    });

    group('media attachments', () {
      testWidgets('reserves image metadata dimensions while bytes load', (
        tester,
      ) async {
        const url = 'https://example.com/content-shaped-loading.png';
        final response = Completer<http.Response>();
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![image]($url)',
              channelNames: {'general': 'general-id'},
              tags: [
                ['imeta', 'url $url', 'm image/png', 'dim 1200x2400'],
              ],
            ),
            disableAnimations: true,
            overrides: [
              mediaGetAuthServiceProvider.overrideWithValue(
                MediaGetAuthService(baseUrl: 'https://example.com', nsec: null),
              ),
              mediaHttpClientProvider.overrideWithValue(
                MockClient((_) => response.future),
              ),
            ],
          ),
        );
        await tester.pump();
        final preview = find.byKey(
          const ValueKey('message-media-image-preview:$url'),
        );
        final before = tester.getSize(preview);
        expect(before.height, 240);
        expect(before.width, 120);
        expect(find.byType(MediaLoadingPlaceholder), findsOneWidget);
        response.complete(
          http.Response.bytes(
            base64Decode(
              'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aL1sAAAAASUVORK5CYII=',
            ),
            200,
          ),
        );
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 100)),
        );
        await tester.pumpAndSettle();
        expect(find.byType(MediaLoadingPlaceholder), findsNothing);
        expect(tester.getSize(preview), before);
        expect(tester.takeException(), isNull);
      });

      testWidgets('uses the shared Buzz loader while a voice note loads', (
        tester,
      ) async {
        const url = 'https://example.com/media/loading-voice-note.mp4';

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![audio]($url)',
              tags: [
                [
                  'imeta',
                  'url $url',
                  'm video/mp4',
                  'duration 3.0',
                  'filename voice-note-loading.mp4',
                ],
              ],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(
                _LoadingVoiceNotePlayer.new,
              ),
            ],
          ),
        );
        await tester.pump();

        expect(
          find.descendant(
            of: find.byType(SkeletonShimmer),
            matching: find.byType(VoiceNoteWaveform),
          ),
          findsOneWidget,
        );
        expect(
          tester
              .widget<VoiceNoteWaveform>(find.byType(VoiceNoteWaveform))
              .onSeek,
          isNull,
        );
        expect(find.text('0:03'), findsOneWidget);
        expect(find.byType(BuzzLoadingIndicator), findsOneWidget);
        final spinner = find.byType(BuzzLoadingIndicator);
        expect(tester.getSize(spinner), const Size.square(18));
        expect(
          tester.widget<BuzzLoadingIndicator>(spinner).color,
          tester.element(spinner).colors.onSecondaryContainer,
        );

        expect(find.byType(CircularProgressIndicator), findsNothing);
        expect(
          find.bySemanticsLabel('Cancel voice note loading'),
          findsOneWidget,
        );
        expect(find.bySemanticsLabel('Loading voice note'), findsNothing);
      });

      testWidgets(
        'voice waveform semantics return only when playback is ready',
        (tester) async {
          final semantics = tester.ensureSemantics();

          final player = _ReadyTransitionVoiceNotePlayer();
          await tester.pumpWidget(
            _testable(
              const VoiceNoteAttachment.remote(
                url: 'https://example.com/voice.m4a',
                duration: Duration(seconds: 3),
                waveform: [],
              ),
              overrides: [
                voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
              ],
            ),
          );
          await tester.pump();
          expect(find.bySemanticsLabel('Voice note waveform'), findsNothing);
          player.finishLoading();
          await tester.pumpAndSettle();
          final node = tester.getSemantics(
            find.bySemanticsLabel('Voice note waveform'),
          );
          expect(
            node.getSemanticsData().hasAction(SemanticsAction.increase),
            isTrue,
          );
          expect(
            node.getSemanticsData().hasAction(SemanticsAction.decrease),
            isTrue,
          );
          semantics.dispose();
        },
      );

      testWidgets('remote voice notes renew an expired relay assertion', (
        tester,
      ) async {
        final player = _HeadersVoiceNotePlayer();
        final hosted = _ExpiredHostedRelayAuth();
        addTearDown(hosted.dispose);
        final nsec = nostr.Keys.generate().nsec;
        await tester.pumpWidget(
          _testable(
            const VoiceNoteAttachment.remote(
              url: 'https://relay.example/media/voice.m4a',
              duration: Duration(seconds: 3),
              waveform: [],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
              relayConfigProvider.overrideWith(
                () => _FixedRelayConfig(
                  RelayConfig(baseUrl: 'https://relay.example', nsec: nsec),
                ),
              ),
              mediaGetAuthServiceProvider.overrideWithValue(
                MediaGetAuthService(
                  baseUrl: 'https://relay.example',
                  nsec: nsec,
                ),
              ),
              hostedRelayAuthProvider.overrideWithValue(hosted),
            ],
          ),
        );
        await tester.pump();

        final headers = await player.headers!();
        expect(headers['Authorization'], startsWith('Nostr '));
        expect(headers['Nostr-Federated-Identity'], 'Bearer fresh-token');
      });

      testWidgets('routes repeated loading-control taps through toggle', (
        tester,
      ) async {
        const url = 'https://example.com/media/cancel-loading-voice-note.mp4';
        final player = _ToggleTrackingLoadingVoiceNotePlayer();

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![audio]($url)',
              tags: [
                [
                  'imeta',
                  'url $url',
                  'm video/mp4',
                  'duration 3.0',
                  'filename voice-note-loading.mp4',
                ],
              ],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
            ],
          ),
        );
        await tester.pump();

        final control = find.bySemanticsLabel('Cancel voice note loading');
        final controlSemantics = tester.getSemantics(control);
        expect(
          controlSemantics.getSemanticsData().hasAction(SemanticsAction.tap),
          isTrue,
        );
        tester.binding.performSemanticsAction(
          SemanticsActionEvent(
            type: SemanticsAction.tap,
            viewId: tester.view.viewId,
            nodeId: controlSemantics.id,
          ),
        );
        await tester.pump();

        expect(player.toggleCount, 1);

        // Backgrounding cancels the pending load so it can't start playback
        // behind the lock screen.
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        (container.read(appLifecycleProvider.notifier) as _ResumedLifecycle)
            .enter(AppLifecycleState.paused);
        await tester.pump();
        expect(player.pauseCount, 1);
      });

      testWidgets('active buffering playback keeps its pause action', (
        tester,
      ) async {
        const url = 'https://example.com/media/buffering-voice-note.mp4';
        final player = _BufferingVoiceNotePlayer();

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![audio]($url)',
              tags: [
                [
                  'imeta',
                  'url $url',
                  'm video/mp4',
                  'duration 3.0',
                  'filename voice-note-buffering.mp4',
                ],
              ],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
            ],
          ),
        );
        await tester.pump();

        final control = find.bySemanticsLabel('Pause voice note');
        expect(control, findsOneWidget);
        expect(
          tester
              .getSemantics(control)
              .getSemanticsData()
              .hasAction(SemanticsAction.tap),
          isTrue,
        );

        await tester.tap(find.byKey(const ValueKey('voice-note-play-pause')));
        await tester.pump();

        expect(player.toggleCount, 1);
      });

      testWidgets(
        'local preview loading is non-actionable while remote loading cancels',
        (tester) async {
          final backend = _HeldAudioPlayerBackend();
          final player = DeviceVoiceNotePlayerController(
            coordinator: VoiceNotePlaybackCoordinator(),
            client: _NoopHttpClient(),
            player: backend,
          );
          addTearDown(() {
            if (!backend.pathLoad.isCompleted) backend.pathLoad.complete(null);
          });

          await tester.pumpWidget(
            _testable(
              const VoiceNoteAttachment.local(
                path: '/tmp/local-voice-note.m4a',
                duration: Duration(seconds: 3),
                waveform: [],
              ),
              overrides: [
                voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
              ],
            ),
          );
          await tester.pump();

          expect(backend.pathLoad.isCompleted, isFalse);

          final control = find.bySemanticsLabel('Loading voice note');
          final controlSemantics = tester.getSemantics(control);
          expect(control, findsOneWidget);
          expect(
            controlSemantics.getSemanticsData().hasAction(SemanticsAction.tap),
            isFalse,
          );
          expect(
            find.bySemanticsLabel('Cancel voice note loading'),
            findsNothing,
          );
          await tester.tap(find.byKey(const ValueKey('voice-note-play-pause')));
          await tester.pump();
          expect(player.state.canCancelLoading, isFalse);
          expect(backend.pathLoad.isCompleted, isFalse);
        },
      );

      testWidgets('offers an accessible retry after a voice note fails', (
        tester,
      ) async {
        const url = 'https://example.com/media/retry-voice-note.mp4';
        final player = _RetryableVoiceNotePlayer();

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![audio]($url)',
              tags: [
                [
                  'imeta',
                  'url $url',
                  'm video/mp4',
                  'duration 3.0',
                  'filename voice-note-retry.mp4',
                ],
              ],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
            ],
          ),
        );
        await tester.pump();

        expect(find.text('Voice note unavailable'), findsOneWidget);
        expect(find.byTooltip('Retry voice note'), findsOneWidget);
        expect(find.bySemanticsLabel('Retry voice note'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('voice-note-retry-icon')),
          findsOneWidget,
        );

        await tester.tap(find.byTooltip('Retry voice note'));
        await tester.pump();

        expect(player.toggleCount, 1);
        expect(find.byTooltip('Pause voice note'), findsOneWidget);
        expect(find.text('Voice note unavailable'), findsNothing);
      });

      testWidgets('renders desktop packaged voice-note links as audio cards', (
        tester,
      ) async {
        const url = 'https://example.com/media/desktop-voice-note.mp4';

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '[voice-note-desktop.mp4]($url)',
              tags: [
                [
                  'imeta',
                  'url $url',
                  'm video/mp4',
                  'duration 3.0',
                  'filename voice-note-desktop.mp4',
                ],
              ],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(
                _FakeVoiceNotePlayer.new,
              ),
            ],
          ),
        );
        await tester.pump();

        expect(
          find.byKey(const ValueKey('voice-note-attachment:$url')),
          findsOneWidget,
        );
        expect(find.text('voice-note-desktop.mp4'), findsNothing);
      });

      testWidgets('keeps audio-looking links without imeta as ordinary links', (
        tester,
      ) async {
        const url = 'https://example.com/media/not-an-attachment.mp4';

        await tester.pumpWidget(
          _testable(const MessageContent(content: '[recording.mp4]($url)')),
        );
        await tester.pump();

        expect(
          find.byKey(const ValueKey('voice-note-attachment:$url')),
          findsNothing,
        );
        expect(find.text('recording.mp4'), findsOneWidget);
      });

      testWidgets('renders an audio imeta attachment as a voice note card', (
        tester,
      ) async {
        const url = 'https://example.com/media/voice-note.mp4';
        final player = _FakeVoiceNotePlayer();
        final hapticCalls = <MethodCall>[];
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          SystemChannels.platform,
          (call) async {
            if (call.method == 'HapticFeedback.vibrate') hapticCalls.add(call);
            return null;
          },
        );
        addTearDown(
          () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            SystemChannels.platform,
            null,
          ),
        );
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![audio]($url)',
              tags: [
                [
                  'imeta',
                  'url $url',
                  'm video/mp4',
                  'duration 3.0',
                  'filename voice-note-test.mp4',
                ],
              ],
            ),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(() => player),
            ],
          ),
        );
        await tester.pump();

        expect(
          find.byKey(const ValueKey('voice-note-attachment:$url')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('voice-note-play-pause')),
          findsOneWidget,
        );
        final cardFinder = find.byKey(
          const ValueKey('voice-note-attachment:$url'),
        );
        final rateFinder = find.byKey(
          const ValueKey('voice-note-playback-rate'),
        );
        final card = tester.widget<Container>(cardFinder);
        expect(card.padding, const EdgeInsets.all(Grid.twelve));
        expect(
          tester.getTopLeft(find.byType(VoiceNoteWaveform)).dx,
          tester
              .getTopLeft(find.byKey(const ValueKey('voice-note-duration')))
              .dx,
        );
        final leadingInset =
            tester
                .getTopLeft(find.byKey(const ValueKey('voice-note-play-pause')))
                .dx -
            tester.getTopLeft(cardFinder).dx;
        final trailingInset =
            tester.getTopRight(cardFinder).dx -
            tester.getTopRight(rateFinder).dx;
        expect(leadingInset, Grid.twelve + 1);
        expect(trailingInset, leadingInset);
        expect(rateFinder, findsOneWidget);
        final rateSize = tester.getSize(rateFinder);
        final ratePadding = tester
            .widgetList<Padding>(
              find.descendant(of: rateFinder, matching: find.byType(Padding)),
            )
            .singleWhere(
              (widget) =>
                  widget.padding ==
                  const EdgeInsets.symmetric(
                    horizontal: Grid.xxs,
                    vertical: Grid.half + Grid.quarter,
                  ),
            );
        expect(
          ratePadding.padding,
          const EdgeInsets.symmetric(
            horizontal: Grid.xxs,
            vertical: Grid.half + Grid.quarter,
          ),
        );
        final rateValueFinder = find.byKey(
          const ValueKey('voice-note-playback-rate-value'),
        );
        hapticCalls.clear();
        await tester.tap(find.byKey(const ValueKey('voice-note-play-pause')));
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 500));
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(
          tester
              .widget<VoiceNoteWaveform>(find.byType(VoiceNoteWaveform))
              .progress,
          greaterThan(0),
        );

        final waveformRect = tester.getRect(find.byType(VoiceNoteWaveform));
        await tester.dragFrom(
          Offset(
            waveformRect.left + waveformRect.width * 0.25,
            waveformRect.center.dy,
          ),
          Offset(waveformRect.width * 0.5, 0),
        );
        await tester.pump();
        expect(player.state.position.inMilliseconds, closeTo(2250, 80));

        expect(tester.widget<Text>(rateValueFinder).data, '1×');
        hapticCalls.clear();
        await tester.tap(rateFinder);
        await tester.pump();
        expect(tester.widget<Text>(rateValueFinder).data, '1.5×');
        expect(player.speed, 1.5);
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(tester.getSize(rateFinder), rateSize);
        await tester.tap(rateFinder);
        await tester.pump();
        expect(tester.widget<Text>(rateValueFinder).data, '2×');
        expect(tester.getSize(rateFinder), rateSize);
        await tester.tap(rateFinder);
        await tester.pump();
        expect(tester.widget<Text>(rateValueFinder).data, '.5×');
        expect(tester.getSize(rateFinder), rateSize);

        // iOS keeps the app running in the background for Huddle audio, so
        // leaving the foreground must stop a playing voice note.
        expect(player.state.isPlaying, isTrue);
        final container = ProviderScope.containerOf(tester.element(cardFinder));
        (container.read(appLifecycleProvider.notifier) as _ResumedLifecycle)
            .enter(AppLifecycleState.paused);
        await tester.pump();
        expect(player.state.isPlaying, isFalse);
        expect(find.byTooltip('Play voice note'), findsOneWidget);
      });

      testWidgets(
        'renders image markdown as a media preview and opens viewer',
        (tester) async {
          await tester.pumpWidget(
            _testable(
              const MessageContent(
                content: 'Look\n![image](https://example.com/media/image.png)',
                tags: [
                  [
                    'imeta',
                    'url https://example.com/media/image.png',
                    'm image/png',
                  ],
                ],
              ),
            ),
          );
          await tester.pumpAndSettle();

          final preview = find.byKey(
            const ValueKey(
              'message-media-image-preview:https://example.com/media/image.png',
            ),
          );
          expect(preview, findsOneWidget);

          await tester.tap(preview);
          await tester.pumpAndSettle();

          final viewer = tester.widget<Scaffold>(
            find.byKey(const ValueKey('message-media-image-viewer')),
          );

          expect(
            find.byKey(const ValueKey('message-media-image-viewer')),
            findsOneWidget,
          );
          expect(viewer.backgroundColor, Colors.black);
          expect(find.byType(AppBar), findsNothing);
          expect(
            find.byKey(const ValueKey('message-media-image-viewer-close')),
            findsOneWidget,
          );

          await tester.tap(
            find.byKey(const ValueKey('message-media-image-viewer-close')),
          );
          await tester.pumpAndSettle();

          expect(
            find.byKey(const ValueKey('message-media-image-viewer')),
            findsNothing,
          );
        },
      );

      testWidgets('uses unique hero tags for repeated identical image urls', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '''
![image](https://example.com/media/repeated.png)
![image](https://example.com/media/repeated.png)
''',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/repeated.png',
                  'm image/png',
                ],
              ],
            ),
          ),
        );
        await tester.pumpAndSettle();

        final heroes = tester.widgetList<Hero>(find.byType(Hero)).toList();
        final heroTags = heroes.map((hero) => hero.tag).toSet();

        expect(heroes, hasLength(2));
        expect(heroTags, hasLength(2));

        await tester.tap(find.byType(Image).first);
        await tester.pumpAndSettle();

        expect(tester.takeException(), isNull);
        expect(
          find.byKey(const ValueKey('message-media-image-viewer')),
          findsOneWidget,
        );
      });

      testWidgets(
        'keeps voice notes out of image carousels for audio-only and mixed media',
        (tester) async {
          const firstAudio = 'https://example.com/media/voice-note-first.mp4';
          const secondAudio = 'https://example.com/media/voice-note-second.mp4';
          const image = 'https://example.com/media/photo.png';

          Widget message(String content, List<List<String>> tags) => _testable(
            MessageContent(content: content, tags: tags),
            overrides: [
              voiceNotePlayerFactoryProvider.overrideWithValue(
                _FakeVoiceNotePlayer.new,
              ),
            ],
          );

          await tester.pumpWidget(
            message('![audio]($firstAudio)\n![audio]($secondAudio)', const [
              [
                'imeta',
                'url $firstAudio',
                'm video/mp4',
                'filename voice-note-first.mp4',
              ],
              [
                'imeta',
                'url $secondAudio',
                'm video/mp4',
                'filename voice-note-second.mp4',
              ],
            ]),
          );
          await tester.pumpAndSettle();
          expect(
            find.byKey(const ValueKey('message-media-carousel')),
            findsNothing,
          );
          expect(find.byType(VoiceNoteAttachment), findsNWidgets(2));

          await tester.pumpWidget(
            message('![image]($image)\n![audio]($firstAudio)', const [
              ['imeta', 'url $image', 'm image/png'],
              [
                'imeta',
                'url $firstAudio',
                'm video/mp4',
                'filename voice-note-first.mp4',
              ],
            ]),
          );
          await tester.pumpAndSettle();
          expect(
            find.byKey(const ValueKey('message-media-carousel')),
            findsNothing,
          );
          expect(find.byType(VoiceNoteAttachment), findsOneWidget);
          expect(_imagePreview(image), findsOneWidget);
        },
      );

      testWidgets(
        'groups uploaded photos into a carousel and opens the full gallery',
        (tester) async {
          const first = 'https://example.com/media/one.png';
          // The second destination is escaped; the carousel must unescape it.
          const second = 'https://example.com/media/two_2.png';
          const third = 'https://example.com/media/three.png';
          await tester.pumpWidget(
            _testable(
              const MessageContent(
                content:
                    '''
Photos
![image]($first)
![image](https://example.com/media/two\\_2.png)
![image]($third)
''',
                tags: [
                  ['imeta', 'url $first', 'm image/png', 'alt First photo'],
                  ['imeta', 'url $second', 'm image/png', 'alt Second photo'],
                  ['imeta', 'url $third', 'm image/png', 'alt Third photo'],
                ],
              ),
            ),
          );
          await tester.pumpAndSettle();

          final carousel = find.byKey(const ValueKey('message-media-carousel'));
          expect(carousel, findsOneWidget);
          expect(find.text('3 images'), findsOneWidget);

          await tester.drag(carousel, const Offset(-600, 0));
          await tester.pumpAndSettle();

          await tester.tap(
            find.byKey(const ValueKey('message-media-carousel-item:$second')),
          );
          await tester.pumpAndSettle();

          expect(
            find.byKey(const ValueKey('message-media-image-viewer')),
            findsOneWidget,
          );
          expect(
            find.byKey(const ValueKey('message-media-image-viewer-pagination')),
            findsOneWidget,
          );
          final displayedImage = tester.widget<MediaImage>(
            find.byKey(const ValueKey('message-media-image-viewer-image:1')),
          );
          expect(displayedImage.decodeWidth, isNotNull);
          expect(
            tester.widget<PageIndicator>(find.byType(PageIndicator)).selected,
            1,
          );

          await tester.fling(
            find.byKey(const ValueKey('message-media-image-viewer-pages')),
            const Offset(-700, 0),
            1200,
          );
          await tester.pumpAndSettle();

          expect(
            tester.widget<PageIndicator>(find.byType(PageIndicator)).selected,
            2,
          );
          expect(find.bySemanticsLabel('Image 3 of 3'), findsOneWidget);
        },
      );

      testWidgets(
        'paints neighboring photos through the avatar gutter after paging',
        (tester) async {
          const connectivity = MethodChannel(
            'dev.fluttercommunity.plus/connectivity_status',
          );
          tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            connectivity,
            (_) async => null,
          );
          addTearDown(
            () => tester.binding.defaultBinaryMessenger
                .setMockMethodCallHandler(connectivity, null),
          );
          _setSurfaceSize(tester, const Size(390, 844));
          addTearDown(tester.view.resetPhysicalSize);
          addTearDown(tester.view.resetDevicePixelRatio);
          const urls = [
            'https://example.com/media/gutter-one.png',
            'https://example.com/media/gutter-two.png',
            'https://example.com/media/gutter-three.png',
          ];
          final boundaryKey = GlobalKey();
          await tester.pumpWidget(
            _testable(
              RepaintBoundary(
                key: boundaryKey,
                child: Padding(
                  padding: const EdgeInsets.only(left: 64, right: 16),
                  child: MessageContent(
                    mediaCarouselTrailingOverflow: 16,
                    content: urls.map((url) => '![image]($url)').join('\n'),
                    tags: [
                      for (final url in urls)
                        ['imeta', 'url $url', 'm image/png'],
                    ],
                  ),
                ),
              ),
            ),
          );
          await tester.pumpAndSettle();
          final carousel = find.byKey(const ValueKey('message-media-carousel'));
          final scroll = tester.widget<CustomScrollView>(
            find.descendant(
              of: carousel,
              matching: find.byType(CustomScrollView),
            ),
          );
          final controller = scroll.controller! as PageController;
          final first = find.byKey(
            ValueKey('message-media-carousel-item:${urls[0]}'),
          );
          expect(tester.getRect(first).left, 64);
          final sampleY = tester.getRect(first).top.toInt() + 30;

          Future<List<int>> pixel(int x) async {
            return (await tester.runAsync(() async {
              final boundary =
                  boundaryKey.currentContext!.findRenderObject()!
                      as RenderRepaintBoundary;
              final image = await boundary.toImage(pixelRatio: 1);
              final bytes = (await image.toByteData(
                format: ui.ImageByteFormat.rawRgba,
              ))!;
              final offset = (sampleY * image.width + x) * 4;
              final rgba = bytes.buffer.asUint8List().sublist(
                offset,
                offset + 4,
              );
              image.dispose();
              return rgba;
            }))!;
          }

          final photoColor = await pixel(100);
          expect(await pixel(20), isNot(photoColor));
          controller.jumpToPage(1);
          await tester.pumpAndSettle();
          // A layout-only assertion missed the original bug: the old sliver
          // retained the image but stopped painting it in this visible gutter.
          expect(tester.getRect(first).right, closeTo(64 - Grid.half, 0.01));
          expect(await pixel(20), photoColor);
          await tester.pump(const Duration(seconds: 2));
          expect(await pixel(20), photoColor);

          controller.jumpToPage(2);
          await tester.pumpAndSettle();
          final last = find.byKey(
            ValueKey('message-media-carousel-item:${urls[2]}'),
          );
          expect(
            tester.getRect(carousel).right - tester.getRect(last).right,
            closeTo(Grid.gutter, 0.01),
          );
          expect(await pixel(20), photoColor);
          controller.jumpToPage(0);
          await tester.pumpAndSettle();
          expect(tester.getRect(first).left, 64);
          expect(await pixel(20), isNot(photoColor));
        },
      );

      testWidgets('jumps to a selected gallery dot when motion is disabled', (
        tester,
      ) async {
        const first = 'https://example.com/media/reduced-motion-one.png';
        const second = 'https://example.com/media/reduced-motion-two.png';
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content:
                  '''
![image]($first)
![image]($second)
''',
              tags: [
                ['imeta', 'url $first', 'm image/png'],
                ['imeta', 'url $second', 'm image/png'],
              ],
            ),
            disableAnimations: true,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(
          find.byKey(const ValueKey('message-media-carousel-item:$first')),
        );
        await tester.pumpAndSettle();
        final indicatorFinder = find.byType(PageIndicator);
        await tester.tap(find.byKey(const ValueKey('page-indicator-dot-1')));
        await tester.pump();
        expect(tester.widget<PageIndicator>(indicatorFinder).selected, 1);
        final pages = tester.widget<PageView>(
          find.byKey(const ValueKey('message-media-image-viewer-pages')),
        );
        expect(pages.controller!.page, 1);
        expect(tester.takeException(), isNull);
      });

      testWidgets('uses glass photo controls and image pagination on iOS', (
        tester,
      ) async {
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);
        await tester.pumpWidget(
          _testable(
            MediaImageViewerPage(
              imageUrl: 'https://example.com/one.png',
              heroTag: 'one',
              galleryItems: const [
                MediaViewerImage(
                  url: 'https://example.com/one.png',
                  heroTag: 'one',
                ),
                MediaViewerImage(
                  url: 'https://example.com/two.png',
                  heroTag: 'two',
                ),
              ],
              onReply: () {},
              onMore: (_, _) {},
            ),
          ),
        );
        await tester.pumpAndSettle();
        final views = tester.widgetList<UiKitView>(find.byType(UiKitView));
        final pagination = views.singleWhere(
          (view) => view.viewType == 'buzz/theme_pagination_glass',
        );
        final params = pagination.creationParams! as Map<String, Object>;
        expect(params['accessibilityLabel'], 'Image');
        expect(params['containerHeight'], 48);
        expect(params['brightness'], 'dark');
        expect(params['count'], 2);
        expect(params['selected'], 0);
        final buttons = views.where(
          (view) => view.viewType == 'buzz/navigation_glass',
        );
        expect(
          buttons.map(
            (view) => (view.creationParams! as Map<String, Object>)['icon'],
          ),
          unorderedEquals(['reply', 'more']),
        );
        expect(tester.takeException(), isNull);
        debugDefaultTargetPlatformOverride = null;
      });

      testWidgets('resets carousel paging when gallery images change', (
        tester,
      ) async {
        const firstGallery = [
          'https://example.com/media/first-a.png',
          'https://example.com/media/first-b.png',
          'https://example.com/media/first-c.png',
        ];
        const secondGallery = [
          'https://example.com/media/second-a.png',
          'https://example.com/media/second-b.png',
        ];

        Widget gallery(List<String> urls) => _testable(
          MessageContent(
            content: urls.map((url) => '![image]($url)').join('\n'),
            tags: [
              for (final url in urls) ['imeta', 'url $url', 'm image/png'],
            ],
          ),
        );

        await tester.pumpWidget(gallery(firstGallery));
        await tester.pumpAndSettle();
        final firstCarousel = tester.widget<CustomScrollView>(
          find.descendant(
            of: find.byKey(const ValueKey('message-media-carousel')),
            matching: find.byType(CustomScrollView),
          ),
        );

        await tester.fling(
          find.byKey(const ValueKey('message-media-carousel')),
          const Offset(-700, 0),
          1200,
        );
        await tester.pumpAndSettle();
        expect(
          (firstCarousel.controller! as PageController).page,
          greaterThan(0),
        );

        await tester.pumpWidget(gallery(secondGallery));
        await tester.pumpAndSettle();
        final secondCarousel = tester.widget<CustomScrollView>(
          find.descendant(
            of: find.byKey(const ValueKey('message-media-carousel')),
            matching: find.byType(CustomScrollView),
          ),
        );

        expect(
          secondCarousel.controller,
          isNot(same(firstCarousel.controller)),
        );
        expect((secondCarousel.controller! as PageController).page, 0);
      });

      testWidgets(
        'disables hero on close after the fullscreen image is transformed',
        (tester) async {
          const imageUrl = 'https://example.com/media/transformed.png';

          await tester.pumpWidget(
            _testable(
              const MessageContent(
                content:
                    'Look\n![image](https://example.com/media/transformed.png)',
                tags: [
                  [
                    'imeta',
                    'url https://example.com/media/transformed.png',
                    'm image/png',
                  ],
                ],
              ),
            ),
          );
          await tester.pumpAndSettle();

          final transformationController = await _openImageViewer(
            tester,
            imageUrl,
          );

          expect(_isImageViewerHeroEnabled(tester), isTrue);

          _applyImageViewerTransform(
            transformationController,
            dx: 24.0,
            dy: 18.0,
            scale: 1.5,
          );
          await tester.pump();

          await tester.tap(
            find.byKey(const ValueKey('message-media-image-viewer-close')),
          );
          await tester.pump();

          expect(_isImageViewerHeroEnabled(tester), isFalse);

          await tester.pumpAndSettle();

          expect(tester.takeException(), isNull);
          expect(
            find.byKey(const ValueKey('message-media-image-viewer')),
            findsNothing,
          );
        },
      );

      testWidgets('double tap resets the fullscreen image transform', (
        tester,
      ) async {
        const imageUrl = 'https://example.com/media/double-tap-reset.png';

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content:
                  'Look\n![image](https://example.com/media/double-tap-reset.png)',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/double-tap-reset.png',
                  'm image/png',
                ],
              ],
            ),
          ),
        );
        await tester.pumpAndSettle();

        final transformationController = await _openImageViewer(
          tester,
          imageUrl,
        );
        _applyImageViewerTransform(
          transformationController,
          dx: 32,
          dy: 24,
          scale: 2,
        );
        await tester.pump();

        final gestureSurface = find.byKey(
          const ValueKey('message-media-image-viewer-gesture:0'),
        );
        await tester.tap(gestureSurface);
        await tester.pump(const Duration(milliseconds: 50));
        await tester.tap(gestureSurface);
        await tester.pumpAndSettle();

        expect(
          transformationController.value.storage,
          orderedEquals(Matrix4.identity().storage),
        );
        expect(_isImageViewerHeroEnabled(tester), isTrue);
      });

      testWidgets('swiping down dismisses the fullscreen gallery', (
        tester,
      ) async {
        const imageUrl = 'https://example.com/media/swipe-dismiss.png';

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content:
                  'Look\n![image](https://example.com/media/swipe-dismiss.png)',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/swipe-dismiss.png',
                  'm image/png',
                ],
              ],
            ),
          ),
        );
        await tester.pumpAndSettle();
        await _openImageViewer(tester, imageUrl);

        await tester.drag(
          find.byKey(const ValueKey('message-media-image-viewer-gesture:0')),
          const Offset(0, 180),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('message-media-image-viewer')),
          findsNothing,
        );
      });

      testWidgets(
        'disables hero on back navigation after the fullscreen image is transformed',
        (tester) async {
          const imageUrl = 'https://example.com/media/transformed-back.png';

          await tester.pumpWidget(
            _testable(
              const MessageContent(
                content:
                    'Look\n![image](https://example.com/media/transformed-back.png)',
                tags: [
                  [
                    'imeta',
                    'url https://example.com/media/transformed-back.png',
                    'm image/png',
                  ],
                ],
              ),
            ),
          );
          await tester.pumpAndSettle();

          final transformationController = await _openImageViewer(
            tester,
            imageUrl,
          );

          _applyImageViewerTransform(
            transformationController,
            dx: 32.0,
            dy: 20.0,
            scale: 1.4,
          );
          await tester.pump();

          final popRouteFuture = tester.binding.handlePopRoute();
          await tester.pump();

          await popRouteFuture;
          await tester.pumpAndSettle();

          expect(tester.takeException(), isNull);
          expect(
            find.byKey(const ValueKey('message-media-image-viewer')),
            findsNothing,
          );
        },
      );

      testWidgets('caps tall image previews to a bounded inline size', (
        tester,
      ) async {
        _setSurfaceSize(tester, const Size(400, 800));
        addTearDown(() {
          tester.view.resetPhysicalSize();
          tester.view.resetDevicePixelRatio();
        });

        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![image](https://example.com/media/tall.png)',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/tall.png',
                  'm image/png',
                  'dim 1200x2400',
                ],
              ],
            ),
          ),
        );
        await tester.pumpAndSettle();

        final preview = find.byKey(
          const ValueKey(
            'message-media-image-preview:https://example.com/media/tall.png',
          ),
        );
        final size = tester.getSize(preview);

        expect(size.height, closeTo(240, 0.1));
        expect(size.width, closeTo(120, 0.1));
      });

      testWidgets(
        'reserves no-dim image bounds without cropping decoded content',
        (tester) async {
          _setSurfaceSize(tester, const Size(400, 800));
          addTearDown(() {
            tester.view.resetPhysicalSize();
            tester.view.resetDevicePixelRatio();
          });

          const previewKey = ValueKey(
            'message-media-image-preview:https://example.com/media/no-dim.png',
          );

          await tester.pumpWidget(
            _testable(
              const MessageContent(
                content: '![image](https://example.com/media/no-dim.png)',
                tags: [
                  [
                    'imeta',
                    'url https://example.com/media/no-dim.png',
                    'm image/png',
                  ],
                ],
              ),
            ),
          );
          await tester.pump();

          final preview = tester.widget<Container>(find.byKey(previewKey));
          final image = tester.widget<Image>(
            find.descendant(
              of: find.byKey(previewKey),
              matching: find.byType(Image),
            ),
          );

          expect(preview.constraints, isNotNull);
          expect(preview.constraints!.minWidth, closeTo(288, 0.1));
          expect(preview.constraints!.minHeight, closeTo(240, 0.1));
          expect(preview.constraints!.maxWidth, closeTo(288, 0.1));
          expect(preview.constraints!.maxHeight, closeTo(240, 0.1));
          expect(image.fit, BoxFit.contain);
        },
      );

      testWidgets('renders video markdown as a video preview', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![video](https://example.com/media/clip.mp4)',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/clip.mp4',
                  'm video/mp4',
                  'image https://example.com/media/poster.jpg',
                ],
              ],
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(
            const ValueKey(
              'message-media-video-preview:https://example.com/media/clip.mp4',
            ),
          ),
          findsOneWidget,
        );
        expect(find.byIcon(BuzzIcons.play), findsOneWidget);
      });

      testWidgets(
        'tapping video preview opens overlay viewer with close button',
        (tester) async {
          await tester.pumpWidget(
            _testable(
              const MessageContent(
                content: '![video](https://example.com/media/clip.mp4)',
                tags: [
                  [
                    'imeta',
                    'url https://example.com/media/clip.mp4',
                    'm video/mp4',
                  ],
                ],
              ),
              disableAnimations: true,
            ),
          );
          await tester.pumpAndSettle();

          final preview = find.byKey(
            const ValueKey(
              'message-media-video-preview:https://example.com/media/clip.mp4',
            ),
          );
          expect(preview, findsOneWidget);

          await tester.tap(preview);
          await tester.pumpAndSettle();

          // Video viewer opens as a modal overlay (no AppBar)
          final viewer = tester.widget<Scaffold>(
            find.byKey(const ValueKey('message-media-video-viewer')),
          );
          expect(
            find.byKey(const ValueKey('message-media-video-viewer')),
            findsOneWidget,
          );
          expect(viewer.backgroundColor, Colors.black);
          expect(viewer.appBar, isNull);
          expect(
            find.descendant(
              of: find.byKey(
                const ValueKey('message-media-video-viewer-reply-thread'),
              ),
              matching: find.byType(IconButton),
            ),
            findsNothing,
          );

          // Close button is present
          expect(
            find.byKey(const ValueKey('message-media-video-viewer-close')),
            findsOneWidget,
          );

          // Tapping close dismisses the viewer
          await tester.tap(
            find.byKey(const ValueKey('message-media-video-viewer-close')),
          );
          await tester.pumpAndSettle();

          expect(
            find.byKey(const ValueKey('message-media-video-viewer')),
            findsNothing,
          );
        },
      );

      testWidgets('swiping down on the video dismisses its viewer', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![video](https://example.com/media/clip.mp4)',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/clip.mp4',
                  'm video/mp4',
                ],
              ],
            ),
            disableAnimations: true,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(
          find.byKey(
            const ValueKey(
              'message-media-video-preview:https://example.com/media/clip.mp4',
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.drag(
          find.byKey(const ValueKey('message-media-video-viewer-gesture')),
          const Offset(0, 140),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('message-media-video-viewer')),
          findsNothing,
        );
      });

      testWidgets('treats only mp4 fallback URLs as videos', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '''
![mp4](https://example.com/media/clip.mp4)
![mov](https://example.com/media/clip.mov)
''',
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(
            const ValueKey(
              'message-media-video-preview:https://example.com/media/clip.mp4',
            ),
          ),
          findsOneWidget,
        );
        expect(
          find.byKey(
            const ValueKey(
              'message-media-video-preview:https://example.com/media/clip.mov',
            ),
          ),
          findsNothing,
        );
        expect(
          find.byKey(
            const ValueKey(
              'message-media-image-preview:https://example.com/media/clip.mov',
            ),
          ),
          findsOneWidget,
        );
      });

      testWidgets('renders an explicitly tagged non-mp4 video preview', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '![video](https://example.com/media/clip.mov)',
              tags: [
                [
                  'imeta',
                  'url https://example.com/media/clip.mov',
                  'm video/quicktime',
                ],
              ],
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(
            const ValueKey(
              'message-media-video-preview:https://example.com/media/clip.mov',
            ),
          ),
          findsOneWidget,
        );
        expect(
          find.byKey(
            const ValueKey(
              'message-media-image-preview:https://example.com/media/clip.mov',
            ),
          ),
          findsNothing,
        );
      });
    });

    group('blockquotes', () {
      testWidgets('renders blockquote with left border', (tester) async {
        await tester.pumpWidget(
          _testable(const MessageContent(content: '> This is a quote')),
        );

        final allText = _allRichText(tester);
        expect(allText, contains('This is a quote'));
        // Should strip the > prefix.
        expect(allText, isNot(contains('> This')));
      });
    });

    group('Buzz permalink chips', () {
      testWidgets('keeps authored Buzz labels as ordinary links', (
        tester,
      ) async {
        final owner = 'ab' * 32;
        final id = 'cd' * 32;
        const channelId = '580ca78b-9dae-46f3-8854-bd671853ba32';
        final links = {
          'Open message': 'buzz://message?channel=$channelId&id=$id',
          'Open channel': 'buzz://channel/$channelId',
          'Release candidate': 'buzz://pr?id=$id&owner=$owner&d=buzz',
        };

        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: links.entries
                  .map((entry) => '[${entry.key}](${entry.value})')
                  .join(' '),
            ),
          ),
        );
        await tester.pump();

        for (final entry in links.entries) {
          expect(
            find.byKey(ValueKey('buzz-link-chip:${entry.value}')),
            findsNothing,
          );
          // Repository links have no tap, so they stay a widget with a hold.
          expect(
            entry.key == 'Release candidate'
                ? find.text(entry.key)
                : findLinkParagraph(entry.key),
            findsOneWidget,
          );
        }
      });

      testWidgets('preserves formatting in authored Buzz labels', (
        tester,
      ) async {
        const channelId = '580ca78b-9dae-46f3-8854-bd671853ba32';
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '[**design discussion**](buzz://channel/$channelId)',
            ),
          ),
        );
        await tester.pump();

        expect(_hasBoldSpan(tester, 'design discussion'), isTrue);
      });

      testWidgets(
        'renders message, channel, repo, PR, and issue links as chips',
        (tester) async {
          final owner = 'ab' * 32;
          final id = 'cd' * 32;
          const channelId = '580ca78b-9dae-46f3-8854-bd671853ba32';
          final urls = [
            'buzz://message?channel=$channelId&id=$id',
            'buzz://channel/$channelId',
            'buzz://repo?owner=$owner&d=buzz',
            'buzz://pr?id=$id&owner=$owner&d=buzz',
            'buzz://issue?id=$id&owner=$owner&d=buzz',
          ];
          await tester.pumpWidget(
            _testable(
              MessageContent(
                content: urls.join(' '),
                channelNames: const {'engineering': channelId},
              ),
            ),
          );
          await tester.pump();

          for (final url in urls) {
            expect(find.byKey(ValueKey('buzz-link-chip:$url')), findsOneWidget);
          }
          expect(find.text('engineering · cdcdcdcd'), findsOneWidget);
          expect(find.text('engineering'), findsOneWidget);
          expect(find.text('buzz'), findsOneWidget);
          expect(find.text('buzz · cdcdcdcd'), findsNWidgets(2));
          expect(find.byIcon(BuzzIcons.messageSquare), findsOneWidget);
          expect(find.byIcon(BuzzIcons.hash), findsOneWidget);
          expect(find.byIcon(BuzzIcons.folderGit2), findsOneWidget);
          expect(find.byIcon(BuzzIcons.gitPullRequest), findsOneWidget);
          expect(find.byIcon(BuzzIcons.circleDot), findsOneWidget);
          expect(
            find.bySemanticsLabel(
              'Open message cdcdcdcd in channel engineering',
            ),
            findsOneWidget,
          );
          expect(
            find.bySemanticsLabel('Pull request cdcdcdcd in repository buzz'),
            findsOneWidget,
          );
          // Repo, PR and issue chips have no destination, so a hold offers
          // only Copy and Share for the exact URL.
          final clipboard = <String>[];
          tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            SystemChannels.platform,
            (call) async {
              if (call.method == 'Clipboard.setData') {
                clipboard.add((call.arguments as Map)['text'] as String);
              }
              return null;
            },
          );
          addTearDown(
            () => tester.binding.defaultBinaryMessenger
                .setMockMethodCallHandler(SystemChannels.platform, null),
          );
          for (final url in urls.skip(2)) {
            await tester.longPress(find.byKey(ValueKey('buzz-link-chip:$url')));
            await tester.pumpAndSettle();
            expect(find.text(url), findsOneWidget, reason: url);
            expect(find.text('Share link'), findsOneWidget, reason: url);
            expect(find.text('Open link'), findsNothing, reason: url);
            await tester.tap(find.text('Copy link'));
            await tester.pumpAndSettle();
            expect(clipboard.last, url);
          }
        },
      );

      testWidgets('uses shortened channel identifiers when names are missing', (
        tester,
      ) async {
        final id = 'cd' * 32;
        const channelId = '580ca78b-9dae-46f3-8854-bd671853ba32';
        final messageUrl = 'buzz://message?channel=$channelId&id=$id';
        const channelUrl = 'buzz://channel/$channelId';

        await tester.pumpWidget(
          _testable(MessageContent(content: '$messageUrl $channelUrl')),
        );
        await tester.pump();

        expect(find.text('580ca78b · cdcdcdcd'), findsOneWidget);
        expect(find.text('580ca78b'), findsOneWidget);
      });
    });

    group('@mentions', () {
      testWidgets('renders @mention with highlight', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Hey @Alice check this out',
              mentionNames: {'pk1': 'Alice'},
            ),
          ),
        );

        // The desktop-style mention chip renders the prefix and label
        // separately so they can be aligned independently.
        expect(find.text('@'), findsOneWidget);
        expect(find.text('Alice'), findsOneWidget);
      });

      testWidgets('renders a known agent mention with the bot chip', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Ask @Helper Bot to investigate',
              mentionNames: {'agent-pubkey': 'Helper Bot'},
              agentMentionPubkeys: {'agent-pubkey'},
              maxLines: 2,
            ),
          ),
        );

        expect(find.byType(BuzzAgentIcon), findsOneWidget);
        expect(find.text('@'), findsNothing);
        expect(find.text('Helper Bot'), findsOneWidget);
      });

      testWidgets('normalizes passed multi-word agent mentions', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Ask @Helper Bot to investigate',
              mentionNames: {'agent-pubkey': 'Helper Bot'},
              agentMentionPubkeys: {'agent-pubkey'},
            ),
          ),
        );

        expect(find.byType(BuzzAgentIcon), findsOneWidget);
        expect(find.text('Helper Bot'), findsOneWidget);
        expect(_allRichText(tester), isNot(contains('Bot Bot')));
      });

      testWidgets('highlights an entire multi-word display name', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Hey @Kenny Lopez can you review this?',
              mentionNames: {'pk1': 'Kenny Lopez'},
            ),
          ),
        );

        expect(find.text('@'), findsOneWidget);
        expect(find.text('Kenny Lopez'), findsOneWidget);
        expect(find.text('@Kenny'), findsNothing);
        expect(_allRichText(tester), isNot(contains('Lopez Lopez')));
      });

      testWidgets('leaves mentions in code and stray backticks as written', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content:
                  '~~~\n@Kenny Lopez ran it\n~~~\n\n'
                  'stray ` tick then **bold** and @Kenny Lopez',
              mentionNames: {'pk1': 'Kenny Lopez'},
            ),
          ),
        );

        final text = _allRichText(tester);
        // The fence keeps the author's space, not the chip's NBSP.
        expect(text, contains('@Kenny Lopez ran it'));
        expect(text, contains('stray ` tick then bold and '));
        // Only the prose mention becomes a chip.
        expect(find.text('Kenny Lopez'), findsOneWidget);
      });

      testWidgets('renders unknown @mention as-is', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Hey @unknown check this',
              mentionNames: {},
            ),
          ),
        );

        expect(find.text('@'), findsOneWidget);
        expect(find.text('unknown'), findsOneWidget);
      });

      testWidgets('does not treat email addresses as mentions', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Email alice@example.com for access',
              mentionNames: {'pk1': 'Alice'},
            ),
          ),
        );

        expect(_allRichText(tester), contains('alice@example.com'));
        expect(find.text('@example.com'), findsNothing);
      });

      testWidgets('mention tap callback fires with pubkey', (tester) async {
        String? tappedPubkey;
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: 'Hey @Alice check this out',
              mentionNames: const {'pk1': 'Alice'},
              onMentionTap: (pubkey) => tappedPubkey = pubkey,
            ),
          ),
        );

        await tester.tap(find.text('Alice'));
        expect(tappedPubkey, 'pk1');
      });

      testWidgets('multi-word mention tap callback fires with pubkey', (
        tester,
      ) async {
        String? tappedPubkey;
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: 'Hey @Kenny Lopez can you review this?',
              mentionNames: const {'pk1': 'Kenny Lopez'},
              onMentionTap: (pubkey) => tappedPubkey = pubkey,
            ),
          ),
        );

        await tester.tap(find.text('Kenny Lopez'));
        expect(tappedPubkey, 'pk1');
      });

      testWidgets('unknown mention renders without tap', (tester) async {
        var tapped = false;
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: 'Hey @unknown check this',
              mentionNames: const {},
              onMentionTap: (_) => tapped = true,
            ),
          ),
        );

        await tester.tap(find.text('unknown'), warnIfMissed: false);
        expect(tapped, isFalse);
      });
    });

    group('#channel links', () {
      testWidgets('renders #channel with highlight', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Check out #general',
              channelNames: {'general': 'ch-id-1'},
            ),
          ),
        );

        expect(find.byIcon(BuzzIcons.hash), findsOneWidget);
        expect(find.text('general'), findsOneWidget);
        expect(find.text('#general'), findsNothing);
      });

      testWidgets('a channel that opens the message is a link, not a heading', (
        tester,
      ) async {
        String? tappedId;
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: '#general is busy',
              channelNames: const {'general': 'ch-id-1'},
              onChannelTap: (id) => tappedId = id,
            ),
          ),
        );

        expect(find.byIcon(BuzzIcons.hash), findsOneWidget);
        expect(
          find.textContaining('is busy', findRichText: true),
          findsWidgets,
        );
        await tester.tap(find.text('general'));
        expect(tappedId, 'ch-id-1');
      });

      testWidgets('channel tap callback fires', (tester) async {
        String? tappedId;
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: 'See #general',
              channelNames: const {'general': 'ch-id-1'},
              onChannelTap: (id) => tappedId = id,
            ),
          ),
        );

        await tester.tap(find.text('general'));
        expect(tappedId, 'ch-id-1');
      });

      testWidgets('resolved #channel defaults to in-app navigation', (
        tester,
      ) async {
        final channels = Future.value([
          Channel(
            id: '580ca78b-9dae-46f3-8854-bd671853ba32',
            name: 'general',
            channelType: 'stream',
            visibility: 'open',
            description: '',
            createdBy: 'creator',
            createdAt: DateTime(2026),
            memberCount: 1,
            isMember: true,
          ),
        ]);
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: 'See #general'),
            overrides: [
              channelsProvider.overrideWith(
                () => _TestChannelsNotifier(channels),
              ),
            ],
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.text('general'));
        await tester.pump();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MessageContent)),
        );
        expect(
          container.read(pendingDeepLinkProvider),
          const ChannelDeepLink(
            channelId: '580ca78b-9dae-46f3-8854-bd671853ba32',
          ),
        );
      });

      testWidgets('unknown #token stays text', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Took over #8700 from #general',
              channelNames: {'general': 'ch-id-1'},
            ),
          ),
        );

        expect(find.byIcon(BuzzIcons.hash), findsOneWidget);
        expect(find.text('general'), findsOneWidget);
        expect(_allRichText(tester), contains('Took over #8700 from'));
      });

      testWidgets('no #token becomes a chip before channel names load', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(content: 'Check #unknown', channelNames: {}),
          ),
        );

        expect(find.byIcon(BuzzIcons.hash), findsNothing);
        expect(_allRichText(tester), contains('Check #unknown'));
      });

      testWidgets('possessive #channel keeps the pill and the suffix', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: "See #general's pinned plan",
              channelNames: {'general': 'ch-id-1'},
            ),
          ),
        );

        expect(find.byIcon(BuzzIcons.hash), findsOneWidget);
        expect(find.text('general'), findsOneWidget);
        expect(_allRichText(tester), contains("'s pinned plan"));
      });

      testWidgets('does not treat URL fragments as channel links', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'See https://example.com/docs#frag',
              channelNames: {'frag': 'ch-id-1'},
            ),
          ),
        );

        expect(_allRichText(tester), contains('https://example.com/docs#frag'));
        expect(find.text('#frag'), findsNothing);
      });
    });

    // Regression: https://github.com/block/buzz/issues/6124
    //
    // gpt_markdown renders a link's label by recursing with
    // `MarkdownScope.linkLabel`. A token component that claims the label
    // returns a WidgetSpan, which then sits inside the link's own WidgetSpan
    // — and a placeholder nested in a placeholder does not paint on iOS, so
    // the whole link disappears. The components opt out of that scope; these
    // tests fail if any of the `scopes` overrides is removed.
    group('authored link labels', () {
      testWidgets('a #channel label stays link text, not a channel pill', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'See [#2959](https://example.com/x) for details.',
              // Known name and generic token both reach the component; use the
              // known one so the pill would definitely render if not excluded.
              channelNames: {'2959': 'ch-id-1'},
            ),
          ),
        );

        expect(_findRich('#2959'), findsOneWidget);
        expect(find.byIcon(BuzzIcons.hash), findsNothing);
        expect(_hasNestedPlaceholder(tester), isFalse);
      });

      testWidgets('an @mention label stays link text, not a mention pill', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Ask [@Alice](https://example.com/x) about it.',
              mentionNames: {'pk1': 'Alice'},
            ),
          ),
        );

        expect(_findRich('@Alice'), findsOneWidget);
        // The pill splits the label into a separate '@' and name; the link
        // must not.
        expect(find.text('@'), findsNothing);
        expect(_hasNestedPlaceholder(tester), isFalse);
      });

      testWidgets('a label with no token renders unchanged', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'See [ticket 2959](https://example.com/x) for details.',
              channelNames: {'2959': 'ch-id-1'},
            ),
          ),
        );

        expect(_findRich('ticket 2959'), findsOneWidget);
        expect(_hasNestedPlaceholder(tester), isFalse);
      });

      testWidgets('tokens outside a link label still render as pills', (
        tester,
      ) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'See #2959 and @Alice, plus [#2959](https://x.test/y).',
              channelNames: {'2959': 'ch-id-1'},
              mentionNames: {'pk1': 'Alice'},
            ),
          ),
        );

        // Excluding the link-label scope must not disable the components
        // everywhere else: the bare tokens keep their pills.
        expect(find.byIcon(BuzzIcons.hash), findsOneWidget);
        expect(find.text('@'), findsOneWidget);
        expect(find.text('Alice'), findsOneWidget);
        expect(_findRich('#2959'), findsOneWidget);
      });
    });

    group('mixed content', () {
      testWidgets('renders bold with mentions', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '**Important** @Alice please review',
              mentionNames: {'pk1': 'Alice'},
            ),
          ),
        );

        expect(_hasBoldSpan(tester, 'Important'), isTrue);
        expect(find.text('@'), findsOneWidget);
        expect(find.text('Alice'), findsOneWidget);
      });

      testWidgets('preserves markdown around mentions', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: '**@Alice** please review',
              mentionNames: {'pk1': 'Alice'},
            ),
          ),
        );

        expect(find.text('@'), findsOneWidget);
        expect(find.text('Alice'), findsOneWidget);
        expect(_allRichText(tester), isNot(contains('**')));
      });

      testWidgets('renders inline and fenced code in the app code style', (
        tester,
      ) async {
        // Chat bubbles pass this style in; the widget's own fallback is the
        // smaller `bodyMedium`, which would move the expected size.
        await tester.pumpWidget(
          _testable(
            MessageContent(
              content: 'Run `just test` now\n```\nfenced code\n```',
              baseStyle: chatBodyTextStyle,
            ),
          ),
        );

        // gpt_markdown tags inline code with a CodeTextSpan carrying both the
        // resolved text style and the colours the chip behind it is painted
        // with. It renders through BidiRichText, a RichText subclass, so
        // find.byType(RichText) would miss it.
        final codeSpans = <CodeTextSpan>[];
        for (final rich in tester.widgetList<RichText>(
          find.byWidgetPredicate((widget) => widget is RichText),
        )) {
          rich.text.visitChildren((span) {
            if (span is CodeTextSpan && span.text == 'just test') {
              codeSpans.add(span);
            }
            return true;
          });
        }

        expect(codeSpans, hasLength(1));
        final code = codeSpans.single;
        const scheme = lightColorScheme;

        // Inline code scales with the message body.
        expect(code.style?.fontFamily, CodeStyle.fontFamily);
        expect(
          code.style?.fontSize,
          closeTo(chatBodyTextStyle.fontSize! * 13 / 15, 0.001),
        );

        // A fence in the same body reads at the same size as inline code.
        final fence = tester
            .widgetList<RichText>(find.byType(RichText))
            .map((rich) => rich.text)
            .whereType<TextSpan>()
            .singleWhere((span) => span.toPlainText() == 'fenced code');
        expect(fence.style?.fontFamily, CodeStyle.fontFamily);
        expect(fence.style?.fontSize, closeTo(code.style!.fontSize!, 0.001));
        expect(code.style?.color, scheme.onSurface);

        // Chip fill and outline come from the app's code surface rather than
        // the package's `onSurface` tints.
        expect(code.codeStyle.backgroundColor, CodeStyle.background(scheme));
        expect(code.codeStyle.borderColor, CodeStyle.border(scheme));
      });

      testWidgets('scales a standalone fence like inline code', (tester) async {
        // A blank line lifts the fence out of the paragraph, so it renders
        // as its own block and has to apply the system text size itself.
        await tester.pumpWidget(
          _testable(
            Builder(
              builder: (context) => MediaQuery(
                data: MediaQuery.of(
                  context,
                ).copyWith(textScaler: const TextScaler.linear(2)),
                child: MessageContent(
                  content: 'Run `just test` now\n\n```\nfenced code\n```',
                  baseStyle: chatBodyTextStyle,
                ),
              ),
            ),
          ),
        );

        double renderedSize(bool Function(InlineSpan span) matches) {
          for (final rich in tester.widgetList<RichText>(
            find.byWidgetPredicate((widget) => widget is RichText),
          )) {
            double? size;
            rich.text.visitChildren((span) {
              if (span is TextSpan && matches(span)) {
                size = rich.textScaler.scale(span.style!.fontSize!);
              }
              return size == null;
            });
            if (size case final size?) return size;
          }
          throw StateError('span not rendered');
        }

        final inline = renderedSize(
          (span) => span is CodeTextSpan && span.text == 'just test',
        );
        final fence = renderedSize(
          (span) => span.toPlainText() == 'fenced code',
        );
        expect(
          inline,
          closeTo(chatBodyTextStyle.fontSize! * 13 / 15 * 2, 0.01),
        );
        expect(fence, closeTo(inline, 0.01));
      });

      testWidgets('renders code block between paragraphs', (tester) async {
        await tester.pumpWidget(
          _testable(
            const MessageContent(
              content: 'Try this:\n```\nflutter test\n```\nDid it work?',
            ),
          ),
        );

        expect(_findRich('flutter test'), findsWidgets);
        expect(_findRich('Try this:'), findsWidgets);
        expect(_findRich('Did it work?'), findsWidgets);
      });
    });
  });
}
