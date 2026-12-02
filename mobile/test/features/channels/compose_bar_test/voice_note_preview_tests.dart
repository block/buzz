part of '../compose_bar_test.dart';

class _FakeVoiceNotePlayer extends VoiceNotePlayerController {
  VoiceNotePlaybackState _state = const VoiceNotePlaybackState(
    duration: Duration(seconds: 3),
  );

  @override
  VoiceNotePlaybackState get state => _state;
  double speed = 1;

  void failPlayback() {
    _state = _state.copyWith(hasError: true, isPlaying: false);
    notifyListeners();
  }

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

void voiceNotePreviewTests() {
  testWidgets(
    'iOS queued voice note preserves playback through caption layout changes',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(393, 852);
      addTearDown(tester.view.reset);
      final players = <_FakeVoiceNotePlayer>[];
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _TrayPickerService(),
          voiceNoteRecorderFactory: _FakeVoiceNoteRecorder.new,
          voiceNotePlayerFactory: () {
            final player = _FakeVoiceNotePlayer();
            players.add(player);
            return player;
          },
          onSend: (_, _, {mediaTags = const []}) async {},
        ),
      );
      await _tapComposerControl(tester, 'Attachments');
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('attachment-menu-item-voice note')),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('voice-note-recorder-stop')));
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Play voice note'));
      await players.single.seek(const Duration(seconds: 1));
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'Hi');
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      await tester.pumpAndSettle();
      expect(
        tester.getSize(find.byType(VoiceNoteWaveform)).width,
        greaterThan(90),
      );
      tester.view.physicalSize = const Size(375, 667);
      await tester.pumpAndSettle();
      expect(tester.getSize(find.byType(TextField)).width, greaterThan(95));
      tester.view.physicalSize = const Size(844, 390);
      tester.view.viewInsets = const FakeViewPadding(bottom: 273);
      await tester.pumpAndSettle();
      final caption = find.byType(EditableText);
      await tester.tapAt(
        tester.getRect(caption).centerLeft + const Offset(1, 0),
      );
      expect(
        tester.widget<EditableText>(caption).controller.selection.extentOffset,
        0,
      );
      expect(find.byTooltip('Pause voice note').hitTestable(), findsOneWidget);
      expect(players.single.state.position, const Duration(seconds: 1));
      FocusManager.instance.primaryFocus?.unfocus();
      tester.view.viewInsets = FakeViewPadding.zero;
      await tester.pumpAndSettle();
      expect(find.byTooltip('Pause voice note').hitTestable(), findsOneWidget);
      expect(players.single.state.position, const Duration(seconds: 1));
      await _expandComposer(tester);
      tester.view.viewInsets = const FakeViewPadding(bottom: 250);
      players.single.failPlayback();
      await tester.pumpAndSettle();
      expect(
        find.bySemanticsLabel('Voice note unavailable').hitTestable(),
        findsOneWidget,
      );
      await tester.tap(find.byTooltip('Remove voice note').hitTestable());
      await tester.pumpAndSettle();
      expect(find.byTooltip('Remove voice note'), findsNothing);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );
}
