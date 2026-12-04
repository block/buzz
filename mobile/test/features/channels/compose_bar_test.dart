import 'package:buzz/features/channels/message_content.dart';
import 'package:buzz/features/channels/message_mention_pill.dart';
import 'package:buzz/features/channels/voice_note_composer_recorder.dart';
import 'package:clock/clock.dart';
import 'package:buzz/features/channels/composer_transcription.dart';
import 'package:buzz/shared/transcription/device_transcription.dart';
import 'package:buzz/shared/emoji/emoji_data.dart';
import 'package:buzz/shared/emoji/emoji_data_provider.dart';
import 'package:buzz/shared/emoji/emoji_picker.dart';
import 'package:buzz/shared/relay/gif_capability.dart';
import 'package:buzz/shared/widgets/buzz_loading_indicator.dart';
import 'package:buzz/shared/widgets/concentric_sheet_surface.dart';
import 'package:flutter/scheduler.dart';
import 'package:buzz/shared/widgets/ios_glass_navigation_button.dart';
import 'package:buzz/shared/utils/stylus_handwriting.dart';

import 'dart:async';

import 'package:buzz/features/channels/composer_send_origin.dart';

import 'dart:collection';
import 'dart:convert';
import 'dart:io';
import 'dart:ui' as ui;
import 'dart:math' as math;

import 'package:flutter/foundation.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:hooks_riverpod/misc.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart' as http_testing;
import 'package:image_picker/image_picker.dart';
import 'package:buzz/shared/theme/buzz_icons.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/deep_link_dispatcher.dart';
import 'package:buzz/features/channels/open_channel_routes.dart';
import 'package:buzz/shared/auth/auth.dart';
import 'package:buzz/shared/deeplink/deep_link.dart';
import 'package:buzz/shared/verified_profiles/verified_profile.dart';
import 'package:buzz/shared/verified_profiles/verified_profile_directory.dart';
import 'package:buzz/shared/widgets/adaptive_conversation_pane.dart';
import 'package:buzz/shared/deeplink/pending_deep_link_provider.dart';

import '../../shared/community/community_storage_test.dart';

import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/timeline_message.dart';
import 'package:buzz/features/channels/compose_bar.dart';
import 'package:buzz/features/channels/queued_follow_up_row.dart';
import 'package:buzz/features/channels/mentions/mention_candidates_provider.dart';
import 'package:buzz/features/channels/send_message_provider.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/photo_library.dart';
import 'package:buzz/features/channels/voice_note_play_pause_icon.dart';
import 'package:buzz/features/channels/voice_note_recording.dart';
import 'package:buzz/features/channels/voice_note_waveform.dart';
import 'package:buzz/shared/custom_emoji/custom_emoji.dart';
import 'package:buzz/shared/custom_emoji/custom_emoji_provider.dart';
import 'package:buzz/shared/custom_emoji/custom_emoji_render.dart';
import 'package:buzz/shared/agents/owned_agent_directory.dart';
import 'package:buzz/shared/mentions/agent_identity_provider.dart';
import 'package:buzz/shared/mentions/mention_bindings.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/relay/relay_author_provider.dart';
import 'package:buzz/shared/share/pending_share.dart';
import 'package:buzz/shared/drafts/compose_drafts_provider.dart';
import 'package:buzz/shared/profile/user_cache_provider.dart';
import 'package:buzz/shared/profile/user_profile.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/utils/string_utils.dart';
import 'package:buzz/shared/widgets/anchored_popover_menu.dart';
import 'package:buzz/shared/widgets/avatar_image.dart';
import 'package:buzz/shared/widgets/mobile_tab_footer_backdrop.dart';
import 'package:shared_preferences/shared_preferences.dart';

part 'compose_bar_test/exact_mention_tests.dart';
part 'compose_bar_test/ios_controls_tests.dart';
part 'compose_bar_test/voice_note_preview_tests.dart';
part 'compose_bar_test/mixed_gallery_tests.dart';
part 'compose_bar_test/solo_draft_tests.dart';
part 'compose_bar_test/durable_mention_tests.dart';
part 'compose_bar_test/agent_prefill_tests.dart';
part 'compose_bar_test/share_delivery_tests.dart';
part 'compose_bar_test/mention_chip_tests.dart';
part 'compose_bar_test/mention_search_tests.dart';
part 'compose_bar_test/large_roster_tests.dart';

/// A complete 1x1 PNG, for tests that need a frame to decode.
final _decodablePngBytes = base64Decode(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==',
);

final _pngBytes = Uint8List.fromList([
  0x89,
  0x50,
  0x4e,
  0x47,
  0x0d,
  0x0a,
  0x1a,
  0x0a,
  0x00,
  0x00,
  0x00,
  0x0d,
  0x49,
  0x48,
  0x44,
  0x52,
]);

final _gifBytes = Uint8List.fromList([
  ...ascii.encode('GIF89a'),
  0x02,
  0x00,
  0x02,
  0x00,
  0x80,
  0x00,
  0x00,
  0x00,
  0x00,
  0x00,
  0xff,
  0xff,
  0xff,
  0x21,
  0xfe,
  0x05,
  ...ascii.encode('hello'),
  0x00,
  0x21,
  0xff,
  0x0b,
  ...ascii.encode('NETSCAPE2.0'),
  0x03,
  0x01,
  0x00,
  0x00,
  0x00,
  0x21,
  0xf9,
  0x04,
  0x00,
  0x0a,
  0x00,
  0x00,
  0x00,
  0x2c,
  0x00,
  0x00,
  0x00,
  0x00,
  0x02,
  0x00,
  0x02,
  0x00,
  0x00,
  0x02,
  0x02,
  0x44,
  0x01,
  0x00,
  0x3b,
]);

final _apngBytes = Uint8List.fromList([
  0x89,
  0x50,
  0x4e,
  0x47,
  0x0d,
  0x0a,
  0x1a,
  0x0a,
  ..._testPngChunk('acTL', [0, 0, 0, 2, 0, 0, 0, 0]),
  ..._testPngChunk('IEND', const []),
]);

List<int> _testPngChunk(String type, List<int> payload) {
  return [
    payload.length >> 24 & 0xff,
    payload.length >> 16 & 0xff,
    payload.length >> 8 & 0xff,
    payload.length & 0xff,
    ...ascii.encode(type),
    ...payload,
    0,
    0,
    0,
    0,
  ];
}

const _mediaUploadPlatformChannel = MethodChannel('buzz/media_upload');
const _nativeAttachmentPopoverChannel = MethodChannel(
  'buzz/native_attachment_popover',
);

void _setMockMediaUploadPlatformHandler(
  Future<Object?> Function(MethodCall call)? handler,
) {
  TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .setMockMethodCallHandler(_mediaUploadPlatformChannel, handler);
}

void _setMockNativeAttachmentPopoverHandler(
  Future<Object?> Function(MethodCall call)? handler,
) {
  TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .setMockMethodCallHandler(_nativeAttachmentPopoverChannel, handler);
}

Future<void> _sendNativeAttachmentPopoverCall(
  WidgetTester tester,
  String method, [
  Object? arguments,
]) async {
  await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
    _nativeAttachmentPopoverChannel.name,
    _nativeAttachmentPopoverChannel.codec.encodeMethodCall(
      MethodCall(method, arguments),
    ),
    null,
  );
}

/// Shared mock prefs for the compose bar's draft store. Initialized in
/// [main].
late SharedPreferences _testPrefs;

Widget _buildComposeBar({
  Widget? aboveComposer,
  String? queuedEditText,
  VoidCallback? removeEmptyEdit,
  String? hintText,
  required MediaUploadService uploadService,
  required ComposeBarOnSend onSend,
  ComposeBarOnQueueText? onQueueText,
  List<ChannelMember>? draftMembers,
  ValueChanged<bool>? onSendingChanged,
  List<ChannelMember> members = const <ChannelMember>[],
  Future<List<ChannelMember>>? membersFuture,
  Future<List<ChannelMember>> Function()? loadMembers,
  List<AgentDirectoryEntry> relayAgents = const <AgentDirectoryEntry>[],
  List<Channel> channels = const <Channel>[],
  bool stallChannels = false,
  Channel? openedAhead,
  List<ChannelMember> cachedMembers = const <ChannelMember>[],
  String? currentPubkey,
  bool? supportsShowingSystemContextMenu,
  bool? disableAnimations,
  TextScaler? textScaler,
  EdgeInsets? viewPadding,
  List<CustomEmoji> customEmoji = const <CustomEmoji>[],
  RelayConfigNotifier Function()? relayConfig,
  PhotoLibrary photoLibrary = const _EmptyPhotoLibrary(),
  VoidCallback? onFocusRequested,
  FocusNode? focusNode,
  ValueChanged<VoidCallback>? onFocusRestorerChanged,
  AppLifecycleNotifier Function()? appLifecycle,
  String composeBarKey = 'compose-bar',
  String? threadHeadId,
  VoiceNoteRecorder Function()? voiceNoteRecorderFactory,
  VoiceNotePlayerController Function()? voiceNotePlayerFactory,
  Future<List<UserProfile>> Function(String query)? searchPeople,
  List<OwnedAgentDirectoryEntry>? ownedAgents,
  bool ownedAgentsUnknown = false,
  List<TimelineMessage>? prefillScopeMessages,
  List<Override> overrides = const [],
  Widget Function(Widget page)? wrapPage,
}) {
  final page = Scaffold(
    body: SafeArea(
      child: Align(
        alignment: Alignment.bottomCenter,
        child: Builder(
          builder: (context) {
            final composeBar = ComposeBar(
              queuedEditText: queuedEditText,
              removeEmptyEdit: removeEmptyEdit,
              aboveComposer: aboveComposer,
              hintText: hintText,
              key: ValueKey(composeBarKey),
              channelId: 'channel-1',
              draftMembers: draftMembers,
              onSendingChanged: onSendingChanged,
              threadHeadId: threadHeadId,
              focusNode: focusNode,
              onFocusRestorerChanged: onFocusRestorerChanged,
              onFocusRequested: onFocusRequested,
              prefillScopeMessages: prefillScopeMessages,
              onSend: onSend,
              onQueueText: onQueueText,
            );
            if (viewPadding == null) return composeBar;
            return MediaQuery(
              data: MediaQuery.of(context).copyWith(viewPadding: viewPadding),
              child: composeBar,
            );
          },
        ),
      ),
    ),
  );
  return ProviderScope(
    overrides: [
      ...overrides,
      if (ownedAgents != null)
        ownedAgentDirectoryProvider.overrideWith((ref) async => ownedAgents),
      if (ownedAgentsUnknown)
        ownedAgentDirectoryProvider.overrideWith(
          (ref) => Completer<List<OwnedAgentDirectoryEntry>>().future,
        ),
      // Directory people by exact query, found after the real typing pause.
      if (searchPeople != null)
        mentionUserSearchProvider.overrideWith((ref, query) async {
          await Future<void>.delayed(mentionSearchDebounce);
          final people = await searchPeople(query.trim());
          // Like the real search, a finished page is cached by query.
          ref.read(mentionSearchCacheProvider).put(query.trim(), people);
          return people;
        }),
      customEmojiListProvider.overrideWithValue(customEmoji),
      mediaUploadServiceProvider.overrideWithValue(uploadService),
      if (voiceNoteRecorderFactory != null)
        voiceNoteRecorderFactoryProvider.overrideWithValue(
          voiceNoteRecorderFactory,
        ),
      if (voiceNotePlayerFactory != null)
        voiceNotePlayerFactoryProvider.overrideWithValue(
          voiceNotePlayerFactory,
        ),
      photoLibraryProvider.overrideWithValue(photoLibrary),
      currentPubkeyProvider.overrideWith((ref) => currentPubkey),
      channelMembersProvider('channel-1').overrideWith(
        (ref) => loadMembers?.call() ?? membersFuture ?? Future.value(members),
      ),
      agentDirectoryProvider.overrideWith((ref) async => relayAgents),
      agentOwnersProvider.overrideWith((ref) async => const <String, String>{}),
      relayClientProvider.overrideWithValue(
        RelayClient(baseUrl: 'http://localhost:3000'),
      ),
      relayConfigProvider.overrideWith(
        relayConfig ?? _FakeRelayConfigNotifier.new,
      ),
      if (appLifecycle != null) appLifecycleProvider.overrideWith(appLifecycle),
      savedPrefsProvider.overrideWithValue(_testPrefs),
      channelsProvider.overrideWith(
        () => _FakeChannelsNotifier(
          channels,
          cachedMembers: cachedMembers,
          stall: stallChannels,
          openedAhead: openedAhead,
        ),
      ),
    ],
    child: MaterialApp(
      navigatorObservers: [voiceNoteRouteObserver],
      theme: AppTheme.light(),
      builder:
          supportsShowingSystemContextMenu == null &&
              disableAnimations == null &&
              textScaler == null
          ? null
          : (context, child) => MediaQuery(
              data: MediaQuery.of(context).copyWith(
                disableAnimations:
                    disableAnimations ??
                    MediaQuery.disableAnimationsOf(context),
                supportsShowingSystemContextMenu:
                    supportsShowingSystemContextMenu ??
                    MediaQuery.of(context).supportsShowingSystemContextMenu,
                textScaler: textScaler ?? MediaQuery.textScalerOf(context),
              ),
              child: child!,
            ),
      home: wrapPage?.call(page) ?? page,
    ),
  );
}

class _FakeRelayConfigNotifier extends RelayConfigNotifier {
  @override
  RelayConfig build() => RelayConfig(
    baseUrl: 'http://localhost:3000',
    nsec: nostr.Keys.generate().nsec,
  );
}

class _FakeAppLifecycleNotifier extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;

  void setLifecycle(AppLifecycleState value) => state = value;
}

class _EmptyPhotoLibrary implements PhotoLibrary {
  const _EmptyPhotoLibrary();

  @override
  Future<List<RecentPhoto>> loadRecentPhotos() async => const [];

  @override
  Future<List<XFile>> resolveSelectedPhotos(List<RecentPhoto> photos) async =>
      const [];
}

class _FakeVideoUploadService extends MediaUploadService {
  final XFile video;
  XFile? uploadedVideo;

  _FakeVideoUploadService(this.video)
    : super(
        baseUrl: 'https://relay.example',
        nsec: null,
        pickGalleryImage: () async => null,
        pickGalleryVideo: () async => null,
      );

  @override
  Future<XFile?> pickGalleryVideo() async => video;

  @override
  Future<List<XFile>> pickGalleryImages() async => [video];

  @override
  Future<BlobDescriptor> uploadVideo(
    XFile pickedVideo, {
    ValueChanged<double>? onProgress,
    UploadCancellationToken? cancellationToken,
  }) async {
    uploadedVideo = pickedVideo;
    onProgress?.call(1);
    return const BlobDescriptor(
      url: 'https://relay.example/media/test.mp4',
      sha256:
          '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
      size: 32,
      type: 'video/mp4',
      uploaded: 1,
    );
  }
}

class _FakeVoiceNoteUploadService extends MediaUploadService {
  _FakeVoiceNoteUploadService()
    : super(
        baseUrl: 'https://relay.example',
        nsec: null,
        pickGalleryImage: () async => null,
        pickGalleryVideo: () async => null,
      );

  VoiceNoteRecording? uploadedRecording;
  Completer<BlobDescriptor>? pendingVoiceNoteUpload;
  XFile? file;

  @override
  Future<XFile?> pickAttachmentFile() async => file;

  @override
  Future<BlobDescriptor> uploadVoiceNote(
    XFile voiceNote, {
    required Duration duration,
    ValueChanged<double>? onProgress,
    UploadCancellationToken? cancellationToken,
  }) async {
    uploadedRecording = VoiceNoteRecording(
      file: voiceNote,
      duration: duration,
      waveform: const [],
    );
    final pending = pendingVoiceNoteUpload;
    if (pending != null) return pending.future;
    onProgress?.call(1);
    return BlobDescriptor(
      url: 'https://relay.example/media/voice-note.mp4',
      sha256:
          '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
      size: 4,
      type: 'video/mp4',
      uploaded: 1,
      duration: duration.inMilliseconds / 1000,
      filename: voiceNote.name.replaceFirst('.m4a', '.mp4'),
    );
  }
}

class _FakeVoiceNoteRecorder implements VoiceNoteRecorder {
  _FakeVoiceNoteRecorder({this.path = '/tmp/voice-note-test.m4a'});

  final String path;
  final StreamController<double> _levels = StreamController.broadcast(
    sync: true,
  );
  bool started = false;
  bool cancelled = false;
  bool disposed = false;

  @override
  Stream<double> get levels => _levels.stream;

  void emit(double level) => _levels.add(level);

  @override
  Future<void> start() async {
    started = true;
    _levels.add(0.72);
  }

  @override
  Future<VoiceNoteRecording> stop() async => VoiceNoteRecording(
    file: XFile(path, mimeType: 'audio/mp4'),
    duration: const Duration(seconds: 3),
    waveform: const [0.2, 0.7, 0.4, 0.9],
  );

  @override
  Future<void> cancel() async {
    cancelled = true;
  }

  @override
  Future<void> dispose() async {
    disposed = true;
    await _levels.close();
  }
}

class _DelayedVoiceNoteRecorder extends _FakeVoiceNoteRecorder {
  final Completer<void> startup = Completer<void>();
  bool stopCalled = false;

  @override
  Future<void> start() async {
    await startup.future;
    if (!cancelled) await super.start();
  }

  @override
  Future<VoiceNoteRecording> stop() async {
    stopCalled = true;
    return super.stop();
  }
}

class _FakePhotoLibrary implements PhotoLibrary {
  final List<RecentPhoto> photos;

  const _FakePhotoLibrary(this.photos);

  @override
  Future<List<RecentPhoto>> loadRecentPhotos() async => photos;

  @override
  Future<List<XFile>> resolveSelectedPhotos(List<RecentPhoto> photos) async => [
    for (final photo in photos)
      XFile.fromData(_pngBytes, name: '${photo.id}.png'),
  ];
}

/// Relay config that starts from a fixed identity and can be switched
/// in place via [RelayConfigNotifier.update] — simulates a community or
/// account switch while widgets stay mounted.
class _SwitchableRelayConfigNotifier extends RelayConfigNotifier {
  final RelayConfig initial;

  _SwitchableRelayConfigNotifier(this.initial);

  @override
  RelayConfig build() => initial;
}

/// Records DM adds; each lands in this DM unless [refusal] is thrown.
class _DmAgentAdds extends Fake implements ChannelActions {
  _DmAgentAdds({this.refusal, this.gate});

  final Object? refusal;

  /// When set, the add goes out only once this completes, as the relay
  /// session's rate limit holds it.
  final Future<void>? gate;
  final calls = <({String channelId, List<String> pubkeys})>[];

  /// Adds that went out: still wanted once [gate] opened.
  var published = 0;

  @override
  Future<void> addAgentsToDm({
    required String channelId,
    required List<String> pubkeys,
    Future<bool> Function()? mayPublish,
  }) async {
    calls.add((channelId: channelId, pubkeys: pubkeys));
    await gate;
    if (mayPublish != null && !await mayPublish()) {
      throw StateError('Event no longer wanted');
    }
    published++;
    if (refusal case final refusal?) throw refusal;
  }
}

class _RecordingRelaySocket extends RelaySocket {
  final List<Map<String, dynamic>> events;
  final void Function(List<dynamic> message) handleMessage;

  /// Invoked after an event is handed to the socket but before its relay
  /// acknowledgement is delivered. Tests may defer that acknowledgement.
  final Future<void> Function(Map<String, dynamic> event)? beforeAcknowledged;

  /// Invoked after an event has been recorded and acknowledged, before the
  /// caller's `await` resumes. Lets a test interleave state changes (such as
  /// a community switch) between two relay round trips.
  final void Function(Map<String, dynamic> event)? onEventAcknowledged;

  _RecordingRelaySocket(
    this.events,
    this.handleMessage, {
    this.beforeAcknowledged,
    this.onEventAcknowledged,
  }) : super(
         wsUrl: 'ws://localhost',
         nsec: null,
         onMessage: handleMessage,
         onConnected: () {},
         onDisconnected: (_) {},
       );

  @override
  SocketState get state => SocketState.connected;

  @override
  void send(List<dynamic> payload) {
    if (payload case ['EVENT', final Map<String, dynamic> event]) {
      events.add(event);
      final id = event['id'] as String;
      final pending = beforeAcknowledged?.call(event);
      if (pending == null) {
        super.debugHandleOkForTest(['OK', id, true, '']);
        onEventAcknowledged?.call(event);
      } else {
        unawaited(
          pending.then((_) {
            super.debugHandleOkForTest(['OK', id, true, '']);
            onEventAcknowledged?.call(event);
          }),
        );
      }
    }
  }

  @override
  Future<void> disconnect() async {}

  @override
  void dispose() {}
}

class _FakeChannelsNotifier extends ChannelsNotifier {
  final List<Channel> _channels;
  final List<ChannelMember> _cachedMembers;

  /// Keeps the channel list loading, like a slow full reload.
  final bool _stall;

  _FakeChannelsNotifier(
    this._channels, {
    List<ChannelMember> cachedMembers = const [],
    bool stall = false,
    Channel? openedAhead,
  }) : _cachedMembers = cachedMembers,
       _stall = stall,
       _openedAheadChannel = openedAhead;

  final Channel? _openedAheadChannel;

  @override
  List<ChannelMember> cachedMembersForChannel(String channelId) =>
      channelId == 'channel-1' ? _cachedMembers : const [];

  @override
  Future<List<Channel>> build() {
    if (_openedAheadChannel case final channel?) rememberOpened(channel);
    return _stall ? Completer<List<Channel>>().future : Future.value(_channels);
  }

  @override
  Future<void> refresh({bool fetchDirectory = false}) async {
    state = AsyncData(_channels);
  }

  void notifyWithCopy() {
    state = AsyncData([..._channels]);
  }

  void replaceChannels(List<Channel> channels) {
    state = AsyncData(channels);
  }
}

/// A channel list that counts how many times it is iterated.
class _IterationCountingChannels extends ListBase<Channel> {
  _IterationCountingChannels(this._channels);

  final List<Channel> _channels;
  int iterations = 0;

  @override
  Iterator<Channel> get iterator {
    iterations++;
    return _channels.iterator;
  }

  @override
  int get length => _channels.length;

  @override
  set length(int value) => throw UnsupportedError('read-only');

  @override
  Channel operator [](int index) => _channels[index];

  @override
  void operator []=(int index, Channel value) =>
      throw UnsupportedError('read-only');
}

Widget _buildNativePopoverOwnershipHarness({
  required MediaUploadService uploadService,
  required bool includeFirstComposer,
}) {
  return ProviderScope(
    overrides: [
      customEmojiListProvider.overrideWithValue(const []),
      mediaUploadServiceProvider.overrideWithValue(uploadService),
      photoLibraryProvider.overrideWithValue(const _EmptyPhotoLibrary()),
      currentPubkeyProvider.overrideWith((ref) => null),
      channelMembersProvider(
        'channel-1',
      ).overrideWith((ref) => Future.value(const <ChannelMember>[])),
      agentDirectoryProvider.overrideWith(
        (ref) async => const <AgentDirectoryEntry>[],
      ),
      agentOwnersProvider.overrideWith((ref) async => const <String, String>{}),
      relayClientProvider.overrideWithValue(
        RelayClient(baseUrl: 'http://localhost:3000'),
      ),
      relayConfigProvider.overrideWith(_FakeRelayConfigNotifier.new),
      savedPrefsProvider.overrideWithValue(_testPrefs),
      channelsProvider.overrideWith(() => _FakeChannelsNotifier(const [])),
    ],
    child: MaterialApp(
      theme: AppTheme.light(),
      home: Scaffold(
        body: Column(
          mainAxisAlignment: MainAxisAlignment.end,
          children: [
            if (includeFirstComposer)
              ComposeBar(
                key: const ValueKey('first-composer'),
                channelId: 'channel-1',
                onSend: (_, _, {mediaTags = const []}) async {},
              ),
            ComposeBar(
              key: const ValueKey('second-composer'),
              channelId: 'channel-1',
              onSend: (_, _, {mediaTags = const []}) async {},
            ),
          ],
        ),
      ),
    ),
  );
}

void main() {
  for (final isDictation in [false, true]) {
    testWidgets('recording duration limit: dictation=$isDictation', (
      tester,
    ) async {
      var now = DateTime(2026);
      await withClock(Clock(() => now), () async {
        final recorder = _FakeVoiceNoteRecorder();
        var completed = 0;
        await tester.pumpWidget(
          ProviderScope(
            overrides: [
              voiceNoteRecorderFactoryProvider.overrideWithValue(
                () => recorder,
              ),
            ],
            child: MaterialApp(
              home: Scaffold(
                body: VoiceNoteComposerRecorder(
                  isDictation: isDictation,
                  onCancel: () {},
                  onRecorded: (_) => completed++,
                ),
              ),
            ),
          ),
        );
        await tester.pump();
        now = now.add(const Duration(minutes: 5));
        await tester.pump(const Duration(milliseconds: 200));
        expect(completed, isDictation ? 0 : 1);
        expect(
          find.byKey(const ValueKey('voice-note-recorder-duration')),
          isDictation ? findsNothing : findsOneWidget,
        );
        if (!isDictation) expect(find.text('5:00 / 5:00'), findsOneWidget);
        if (isDictation) {
          now = now.add(const Duration(minutes: 5));
          await tester.pump(const Duration(milliseconds: 200));
          expect(completed, 0);
          expect(
            find.byKey(const ValueKey('voice-note-recorder-duration')),
            findsNothing,
          );
          await tester.tap(
            find.byKey(const ValueKey('voice-note-recorder-stop')),
          );
          await tester.pump();
          expect(completed, 1);
        }
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump();
      });
    });
  }

  iosControlsTests();
  voiceNotePreviewTests();
  _mixedGalleryTests();
  soloDraftTests();
  exactMentionTests();
  durableMentionTests();
  agentPrefillTests();
  shareDeliveryTests();
  mentionChipTests();
  mentionSearchTests();
  largeRosterTests();
  TestWidgetsFlutterBinding.ensureInitialized();

  setUp(() async {
    SharedPreferences.setMockInitialValues({});
    _testPrefs = await SharedPreferences.getInstance();
  });

  setUpAll(() {
    _setMockMediaUploadPlatformHandler((call) async {
      switch (call.method) {
        case 'sanitizeImageForUpload':
          final arguments = call.arguments as Map<Object?, Object?>;
          return arguments['bytes'] as Uint8List;
        case 'transcodeImageToJpeg':
          return _pngBytes;
        case 'clipboardHasImage':
          return true;
        default:
          return null;
      }
    });
  });

  tearDownAll(() {
    _setMockMediaUploadPlatformHandler(null);
  });

  group('ComposeBar', () {
    testWidgets('starts compact and grows to the full-width composer', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      expect(find.byType(TextField), findsNothing);
      expect(find.byTooltip('Add attachment').hitTestable(), findsOneWidget);
      expect(find.byTooltip('Emoji').hitTestable(), findsOneWidget);
      expect(find.byKey(const ValueKey('composer-footer-gradient')), findsOne);
      final composerBackdrop = find.descendant(
        of: find.byKey(const ValueKey('composer-footer-gradient')),
        matching: find.byType(MobileTabFooterBackdrop),
      );
      expect(composerBackdrop, findsOneWidget);
      expect(tester.getSize(composerBackdrop).height, 180);
      final compactDecoration =
          tester
                  .widget<Container>(
                    find.byKey(const ValueKey('composer-surface')),
                  )
                  .decoration
              as BoxDecoration;
      expect(compactDecoration.borderRadius, BorderRadius.circular(Radii.full));
      final compactWidth = tester
          .getSize(find.byKey(const ValueKey('composer-width-transition')))
          .width;
      final compactPosition = tester.widget<Transform>(
        find.byKey(const ValueKey('composer-position-transition')),
      );
      expect(
        compactPosition.transform.getTranslation().y,
        Grid.twelve + Grid.quarter,
      );

      await _expandComposer(tester);

      final expandedWidth = tester
          .getSize(find.byKey(const ValueKey('composer-width-transition')))
          .width;
      final expandedDecoration =
          tester
                  .widget<Container>(
                    find.byKey(const ValueKey('composer-surface')),
                  )
                  .decoration
              as BoxDecoration;
      expect(compactWidth, closeTo(expandedWidth - 4 * Grid.twelve, 0.5));
      final expandedPosition = tester.widget<Transform>(
        find.byKey(const ValueKey('composer-position-transition')),
      );
      expect(expandedPosition.transform.getTranslation().y, 0);
      expect(
        expandedDecoration.borderRadius,
        BorderRadius.circular(Radii.full),
      );
      expect(find.byType(TextField), findsOneWidget);
      expect(find.byTooltip('Emoji'), findsOneWidget);
      expect(find.byTooltip('Dictate'), findsNothing);
    });

    testWidgets('opens a queued edit in the composer with its text focused', (
      tester,
    ) async {
      var removed = false;
      await tester.pumpWidget(
        _buildComposeBar(
          queuedEditText: 'Original queued text',
          removeEmptyEdit: () => removed = true,
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend: (text, mentions, {mediaTags = const []}) async {},
        ),
      );
      await tester.pumpAndSettle();
      final field = tester.widget<TextField>(find.byType(TextField));
      expect(field.controller!.text, 'Original queued text');
      expect(field.focusNode!.hasFocus, isTrue);
      final remove = find.text('Remove queued message');
      expect(remove, findsNothing);
      await tester.enterText(find.byType(TextField), '');
      await tester.pumpAndSettle();
      expect(remove, findsOneWidget);
      final pill = tester.getRect(
        find.ancestor(of: remove, matching: find.byType(TextButton)),
      );
      final composer = tester.getRect(
        find.byKey(const ValueKey('composer-surface')),
      );
      expect(pill.center.dx, closeTo(composer.center.dx, 0.5));
      expect(pill.bottom, lessThanOrEqualTo(composer.top + 0.5));
      await tester.enterText(find.byType(TextField), 'Keep editing');
      await tester.pumpAndSettle();
      expect(remove, findsNothing);
      await tester.enterText(find.byType(TextField), '');
      await tester.pumpAndSettle();
      await tester.tap(remove);
      expect(removed, isTrue);
    });

    testWidgets(
      'queued pill follows the right edge throughout composer expansion',
      (tester) async {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend: (text, mentions, {mediaTags = const []}) async {},
            aboveComposer: const QueuedFollowUpRow(
              text: 'Later',
              edit: null,
              remove: null,
              send: null,
            ),
          ),
        );
        await tester.pumpAndSettle();
        double checkEdge() {
          final pill = find.descendant(
            of: find.byType(QueuedFollowUpRow),
            matching: find.byWidgetPredicate(
              (w) =>
                  w is DecoratedBox &&
                  w.decoration is BoxDecoration &&
                  (w.decoration as BoxDecoration).borderRadius ==
                      BorderRadius.circular(24),
            ),
          );
          final surface = find.byKey(
            const ValueKey('composer-ios-concentric-surface'),
          );
          expect(
            tester.getTopRight(pill).dx,
            closeTo(tester.getTopRight(surface).dx, .01),
          );
          final decoration =
              tester.widget<DecoratedBox>(pill).decoration as BoxDecoration;
          expect(
            decoration.color,
            Theme.of(tester.element(pill)).scaffoldBackgroundColor,
          );
          expect(decoration.color!.a, 1);
          final options = find.byKey(const ValueKey('queue-action-menu'));
          final send = find.widgetWithIcon(IconButton, BuzzIcons.arrowUp);
          Rect circle(Finder control) => tester.getRect(
            find.descendant(
              of: control,
              matching: find.byWidgetPredicate(
                (w) =>
                    w is Container &&
                    w.decoration is BoxDecoration &&
                    (w.decoration as BoxDecoration).shape == BoxShape.circle,
              ),
            ),
          );
          expect(circle(send).left - circle(options).right, 8);
          expect(tester.getSize(send), const Size(44, 48));
          expect(tester.getSize(options), const Size(44, 48));
          final nativeMenu = tester.widget<UiKitView>(
            find.descendant(of: options, matching: find.byType(UiKitView)),
          );
          final params = nativeMenu.creationParams as Map;
          expect(
            (params['menu'] as List).map((e) => [e['label'], e['symbol']]),
            [
              ['Send now', 'arrow.up'],
              ['Edit', 'tabler-pencil'],
              ['Cancel', 'xmark'],
            ],
          );
          return tester.getTopRight(surface).dx;
        }

        final collapsed = checkEdge();
        await tester.tap(find.text('Message'));
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 80));
        checkEdge();
        await tester.pumpAndSettle();
        expect(checkEdge(), greaterThan(collapsed));
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    testWidgets('notifies focus intent before attaching the focused field', (
      tester,
    ) async {
      var focusRequested = false;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onFocusRequested: () => focusRequested = true,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await tester.tap(find.text('Message'));
      expect(focusRequested, isTrue);
      await tester.pump();
      await tester.pump();

      expect(find.byType(TextField), findsOneWidget);
      expect(
        tester.widget<TextField>(find.byType(TextField)).focusNode!.hasFocus,
        isTrue,
      );
    });

    testWidgets('uses a parent-owned focus node when provided', (tester) async {
      final focusNode = FocusNode();
      addTearDown(focusNode.dispose);
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          focusNode: focusNode,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await tester.tap(find.text('Message'));
      await tester.pump();
      await tester.pump();

      expect(focusNode.hasFocus, isTrue);
      expect(
        tester.widget<TextField>(find.byType(TextField)).focusNode,
        same(focusNode),
      );
    });

    testWidgets('restores the collapsed editor before requesting focus', (
      tester,
    ) async {
      final focusNode = FocusNode();
      addTearDown(focusNode.dispose);
      VoidCallback? restoreFocus;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          focusNode: focusNode,
          onFocusRestorerChanged: (callback) => restoreFocus = callback,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await tester.tap(find.text('Message'));
      await tester.pump();
      await tester.pump();
      const draft = 'First line  with spacing\n\nLast line';
      await tester.enterText(find.byType(TextField), draft);
      focusNode.unfocus();
      await tester.pump();
      await tester.pumpAndSettle();
      expect(find.byType(TextField), findsNothing);

      final width = tester.widget<FractionallySizedBox>(
        find.byKey(const ValueKey('composer-width-transition')),
      );
      expect(width.widthFactor, 1);
      final surface = tester.widget<Container>(
        find.byKey(const ValueKey('composer-surface')),
      );
      expect(
        surface.padding,
        const EdgeInsets.symmetric(horizontal: 8, vertical: 5),
      );
      final preview = tester.widget<Text>(find.text(draft));
      expect(preview.maxLines, isNull);
      expect(tester.getSize(find.text(draft)).height, greaterThan(40));

      restoreFocus!();
      await tester.pump();
      await tester.pump();

      expect(find.byType(TextField), findsOneWidget);
      expect(focusNode.hasFocus, isTrue);
    });

    testWidgets('keeps hook order when the parent focus node changes', (
      tester,
    ) async {
      final focusNode = FocusNode();
      addTearDown(focusNode.dispose);

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          focusNode: focusNode,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      expect(tester.takeException(), isNull);
    });

    testWidgets('invalidates a registered focus restorer on unmount', (
      tester,
    ) async {
      final callbacks = <VoidCallback>[];
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onFocusRestorerChanged: callbacks.add,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      final registeredRestorer = callbacks.single;

      await tester.pumpWidget(const SizedBox.shrink());

      registeredRestorer();
      await tester.pump();

      expect(tester.takeException(), isNull);
    });

    testWidgets('does not let an old restorer mutate a replacement composer', (
      tester,
    ) async {
      final callbacks = <VoidCallback>[];
      await tester.pumpWidget(
        _buildComposeBar(
          composeBarKey: 'first-compose-bar',
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onFocusRestorerChanged: callbacks.add,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      final oldRestorer = callbacks.single;
      await tester.pumpWidget(
        _buildComposeBar(
          composeBarKey: 'second-compose-bar',
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onFocusRestorerChanged: callbacks.add,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      expect(callbacks, hasLength(2));

      oldRestorer();
      await tester.pump();
      await tester.pump();
      expect(find.byType(TextField), findsNothing);

      callbacks.last();
      await tester.pump();
      await tester.pump();
      expect(find.byType(TextField), findsOneWidget);
      expect(tester.takeException(), isNull);
    });

    testWidgets('starts Android composer motion with the first IME metrics', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        final widthFinder = find.byKey(
          const ValueKey('composer-width-transition'),
        );
        final compactWidth = tester.getSize(widthFinder).width;

        await tester.tap(find.text('Message'));
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 80));

        expect(tester.getSize(widthFinder).width, closeTo(compactWidth, 0.1));

        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        addTearDown(tester.view.reset);
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 40));

        expect(tester.getSize(widthFinder).width, greaterThan(compactWidth));
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('expands Android composer when the IME is already visible', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      addTearDown(() {
        tester.view.reset();
        debugDefaultTargetPlatformOverride = previousPlatform;
      });
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        final widthFinder = find.byKey(
          const ValueKey('composer-width-transition'),
        );
        final compactWidth = tester.getSize(widthFinder).width;

        await tester.tap(find.text('Message'));
        await tester.pumpAndSettle();

        expect(tester.getSize(widthFinder).width, greaterThan(compactWidth));
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('returns to the compact capsule when the keyboard drops', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      await _expandComposer(tester);
      final focusNode = tester
          .widget<TextField>(find.byType(TextField))
          .focusNode!;
      expect(focusNode.hasFocus, isTrue);
      addTearDown(tester.view.reset);

      final backdrop = find.descendant(
        of: find.byKey(const ValueKey('composer-footer-gradient')),
        matching: find.byType(MobileTabFooterBackdrop),
      );
      // The fade gives up one point per point of keyboard inset (logical)
      // until it reaches 100, in both directions and at any keyboard height.
      for (final (inset, height) in [
        (0.0, 180.0),
        (1.0, 179.0),
        (30.0, 150.0),
        (150.0, 100.0),
        (336.0, 100.0),
        (300.0, 100.0),
        (40.0, 140.0),
        (300.0, 100.0),
      ]) {
        tester.view.viewInsets = FakeViewPadding(
          bottom: inset * tester.view.devicePixelRatio,
        );
        await tester.pump();
        expect(
          tester.getSize(backdrop).height,
          height,
          reason: 'keyboard inset $inset',
        );
      }

      // iOS drops the inset while Control Center or the app switcher covers
      // the app, reports `resumed` with it still at zero, and restores the
      // keyboard natively a moment later. That is not a dismissal.
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      tester.view.viewInsets = FakeViewPadding.zero;
      await tester.pumpAndSettle();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await tester.pump(const Duration(milliseconds: 400));
      tester.view.viewInsets = const FakeViewPadding(bottom: 40);
      await tester.pump();
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      await tester.pump(const Duration(seconds: 1));
      await tester.pumpAndSettle();
      expect(find.byType(TextField), findsOneWidget);
      expect(focusNode.hasFocus, isTrue);

      // A keyboard that stays down after the app resumes still collapses the
      // composer once the restore grace has passed.
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      tester.view.viewInsets = FakeViewPadding.zero;
      await tester.pumpAndSettle();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await tester.pump(const Duration(milliseconds: 400));
      expect(find.byType(TextField), findsOneWidget);
      await tester.pump(const Duration(seconds: 1));
      await tester.pumpAndSettle();
      expect(find.byType(TextField), findsNothing);
      expect(focusNode.hasFocus, isFalse);
      expect(tester.getSize(backdrop).height, 180);

      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      await tester.pump();

      tester.view.viewInsets = FakeViewPadding.zero;
      await tester.pumpAndSettle();

      expect(find.byType(TextField), findsNothing);
      expect(focusNode.hasFocus, isFalse);
      final compactDecoration =
          tester
                  .widget<Container>(
                    find.byKey(const ValueKey('composer-surface')),
                  )
                  .decoration
              as BoxDecoration;
      expect(compactDecoration.borderRadius, BorderRadius.circular(Radii.full));

      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();
      expect(find.byType(TextField), findsOneWidget);
      expect(
        tester.widget<TextField>(find.byType(TextField)).focusNode!.hasFocus,
        isTrue,
      );
    });

    testWidgets('return inserts a newline and sending stays on the button', (
      tester,
    ) async {
      var sendCount = 0;
      String? sentContent;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sendCount += 1;
                sentContent = content;
              },
        ),
      );

      await _expandComposer(tester);
      final textField = tester.widget<TextField>(find.byType(TextField));
      expect(textField.keyboardType, TextInputType.multiline);
      expect(textField.textInputAction, TextInputAction.newline);
      expect(textField.onSubmitted, isNull);

      await tester.enterText(find.byType(TextField), 'First line\nSecond line');
      await tester.pumpAndSettle();

      expect(sendCount, 0);
      expect(textField.controller!.text, 'First line\nSecond line');

      final sendButton = find
          .ancestor(
            of: find.byIcon(BuzzIcons.arrowUp),
            matching: find.byType(IconButton),
          )
          .hitTestable();
      await tester.tap(sendButton);
      await tester.pumpAndSettle();

      expect(sendCount, 1);
      expect(sentContent, 'First line\nSecond line');
    });

    testWidgets(
      'holds the draft until local insertion and clears before delivery',
      (tester) async {
        final insertion = Completer<void>();
        final delivery = Completer<void>();
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            overrides: [relaySessionProvider.overrideWith(_ConnectedRelay.new)],
            onQueueText: (_, _, _, _, _, {possiblySent}) async {
              fail('A connected send should use the optimistic timeline.');
            },
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {
                  await insertion.future;
                  ComposerSendOrigin.didInsertLocalMessage();
                  await delivery.future;
                },
          ),
        );

        await _expandComposer(tester);
        const draft = 'First line\nSecond line\nThird line';
        await tester.enterText(find.byType(TextField), draft);
        await tester.pumpAndSettle();
        final surface = find.byKey(const ValueKey('composer-surface'));
        final submittedHeight = tester.getSize(surface).height;
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pump(const Duration(milliseconds: 30));
        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          draft,
        );
        expect(tester.getSize(surface).height, submittedHeight);
        insertion.complete();
        for (var i = 0; i < 20; i++) {
          await tester.pump(const Duration(milliseconds: 20));
          if (tester
              .widget<TextField>(find.byType(TextField))
              .controller!
              .text
              .isEmpty) {
            break;
          }
        }

        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          '',
        );

        delivery.completeError(
          const RelayEventRejectedException('blocked: channel is archived'),
        );
        await tester.pumpAndSettle();
        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          draft,
        );
        expect(find.textContaining('Not sent'), findsOneWidget);
      },
    );

    testWidgets('queued text clears only after a durable commit', (
      tester,
    ) async {
      var write = Completer<void>();
      var relay = _ConnectedRelay(status: SessionStatus.disconnected);
      final ids = <String>[];
      final viewer = 'f' * 64;
      final agent = 'a' * 64;
      var scope = <TimelineMessage>[];
      ComposeDraft? savedDraft() =>
          ProviderScope.containerOf(tester.element(find.byType(ComposeBar)))
              .read(composeDraftsProvider.notifier)
              .draftFor(composeDraftKey('channel-1'));
      Widget composeBar() => _buildComposeBar(
        overrides: [relaySessionProvider.overrideWith(() => relay)],
        currentPubkey: viewer,
        channels: [_makeCurrentChannel()],
        members: [
          ChannelMember(
            pubkey: agent,
            displayName: 'Scout',
            role: 'bot',
            joinedAt: DateTime(2025),
          ),
        ],
        prefillScopeMessages: scope,
        uploadService: _testUploadService(nostr.Keys.generate().nsec),
        onSend: (_, _, {mediaTags = const []}) async {
          fail('Plain text should use the queue.');
        },
        onQueueText: (id, text, content, recipients, tags, {possiblySent}) {
          expect(text, scope.isEmpty ? 'keep this draft' : '@Scout ');
          expect(content, text.trim());
          expect(recipients, scope.isEmpty ? isEmpty : [agent]);
          expect(savedDraft()?.outboxId, id);
          expect(
            savedDraft()?.mentions.map((mention) => mention.pubkey),
            scope.isEmpty ? isEmpty : [agent],
          );
          expect(tags, isEmpty);
          ids.add(id);
          return write.future;
        },
      );
      await tester.pumpWidget(composeBar());
      await _expandComposer(tester);
      final field = find.byType(TextField);
      await tester.enterText(field, 'keep this draft');
      await tester.pumpAndSettle();
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await tester.pump();
      await tester.pump();
      expect(ids, hasLength(1));
      expect(
        tester.widget<TextField>(field).controller!.text,
        'keep this draft',
      );

      write.completeError(StateError('local storage unavailable'));
      await tester.pumpAndSettle();
      expect(
        tester.widget<TextField>(field).controller!.text,
        'keep this draft',
      );

      final messenger = tester.state<ScaffoldMessengerState>(
        find.byType(ScaffoldMessenger),
      );
      messenger.removeCurrentSnackBar();
      await tester.pumpAndSettle();
      write = Completer<void>();
      relay.setStatus(SessionStatus.connected);
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await tester.pump();
      await tester.pump();
      expect(ids, [ids.first, ids.first]);
      write.complete();
      await tester.pumpAndSettle();
      expect(tester.widget<TextField>(field).controller!.text, isEmpty);

      // A prefill appears without saving a draft when opening a conversation.
      scope = [
        TimelineMessage(
          id: 'latest',
          pubkey: viewer,
          createdAt: 20,
          content: '@Scout',
          tags: [
            const ['h', 'channel-1'],
            ['p', agent],
          ],
        ),
      ];
      await tester.pumpWidget(const SizedBox.shrink());
      relay = _ConnectedRelay(status: SessionStatus.disconnected);
      await tester.pumpWidget(composeBar());
      await tester.pumpAndSettle();
      expect(savedDraft(), isNull);
      await _expandComposer(tester);
      expect(tester.widget<TextField>(field).controller!.text, '@Scout ');
      expect(savedDraft(), isNull);

      write = Completer<void>();
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await tester.pump();
      await tester.pump();
      expect(ids, hasLength(3));
      expect(ids.last, isNot(ids.first));
      expect(tester.widget<TextField>(field).controller!.text, '@Scout ');
      write.complete();
      await tester.pumpAndSettle();
      expect(tester.widget<TextField>(field).controller!.text, isEmpty);
      expect(ids, hasLength(3));
      expect(savedDraft(), isNull);
    });

    testWidgets('an offline mention without a roster queues it addressed', (
      tester,
    ) async {
      final agent = 'e' * 64;
      final queued = <(List<String>, List<List<String>>)>[];
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          overrides: [
            relaySessionProvider.overrideWith(
              () => _ConnectedRelay(status: SessionStatus.disconnected),
            ),
          ],
          relayAgents: [_testAgent(agent)],
          // A cold offline start has read no roster yet.
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          onSend: (_, _, {mediaTags = const []}) async {
            fail('Offline text should use the queue.');
          },
          onQueueText: (_, _, _, recipients, tags, {possiblySent}) async {
            queued.add((recipients, tags));
          },
        ),
      );

      await _selectAndSendAgentMention(tester);

      expect(find.byType(AlertDialog), findsNothing);
      expect(queued.single.$1, [agent]);
      expect(queued.single.$2, isEmpty);
    });

    testWidgets('an offline image with a mention still asks about it', (
      tester,
    ) async {
      final agent = 'e' * 64;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: MediaUploadService(
            baseUrl: 'https://relay.example',
            nsec: nostr.Keys.generate().nsec,
            pickGalleryImage: () async =>
                XFile.fromData(_pngBytes, name: 'offline.png'),
            pickGalleryVideo: () async => null,
          ),
          overrides: [
            relaySessionProvider.overrideWith(
              () => _ConnectedRelay(status: SessionStatus.disconnected),
            ),
          ],
          relayAgents: [_testAgent(agent)],
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          onSend: (_, _, {mediaTags = const []}) async {},
          onQueueText: (_, _, _, _, _, {possiblySent}) async {
            fail('An image is not queued.');
          },
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();
      await _selectAndSendAgentMention(tester);

      // Only queued text skips the check; an image sends now.
      expect(find.byType(AlertDialog), findsOneWidget);
    });

    testWidgets('a failed send restores an untouched cleared draft', (
      tester,
    ) async {
      final delivery = Completer<void>();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                ComposerSendOrigin.didInsertLocalMessage();
                await delivery.future;
              },
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'retry me');
      await tester.pumpAndSettle();
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      for (var i = 0; i < 20; i++) {
        await tester.pump(const Duration(milliseconds: 20));
        if (tester
            .widget<TextField>(find.byType(TextField))
            .controller!
            .text
            .isEmpty) {
          break;
        }
      }
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        '',
      );

      delivery.completeError(Exception('relay rejected'));
      await tester.pumpAndSettle();

      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        'retry me',
      );
    });

    for (final recovered in [false, true]) {
      testWidgets('a failed send does not overwrite a new draft '
          '${recovered ? 'recovered from elsewhere' : 'typed during it'}', (
        tester,
      ) async {
        final delivery = Completer<void>();
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {
                  ComposerSendOrigin.didInsertLocalMessage();
                  await delivery.future;
                },
          ),
        );

        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'first draft');
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        for (var i = 0; i < 20; i++) {
          await tester.pump(const Duration(milliseconds: 20));
          if (tester
              .widget<TextField>(find.byType(TextField))
              .controller!
              .text
              .isEmpty) {
            break;
          }
        }
        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          '',
        );

        if (recovered) {
          // Such as an unsent notification reply for this conversation.
          final container = ProviderScope.containerOf(
            tester.element(find.byType(ComposeBar)),
          );
          container
              .read(composeDraftsProvider.notifier)
              .append(
                config: container.read(relayConfigProvider),
                key: composeDraftKey('channel-1'),
                channelId: 'channel-1',
                text: 'new draft',
              );
          await tester.pump();
        } else {
          await tester.enterText(find.byType(TextField), 'new draft');
        }
        delivery.completeError(StateError('relay rejected'));
        await tester.pumpAndSettle();

        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          'new draft',
        );
      });
    }

    const unsentEvent = NostrEvent(
      id: 'event-1',
      pubkey: 'pubkey-1',
      createdAt: 0,
      kind: 9,
      tags: [],
      content: 'hello',
      sig: 'sig-1',
    );

    // Each failure runs against the real relay session. `socket` records
    // published EVENTs and never acknowledges them unless the case says so.
    for (final (name, fail, message, publishes)
        in <
          (
            String,
            Future<void> Function(RelaySessionNotifier session),
            String,
            bool,
          )
        >[
          (
            'a disconnected relay',
            (session) {
              session.debugPauseNow();
              return session.publish(unsentEvent);
            },
            'Not sent. No connection.',
            false,
          ),
          (
            'a timeout before anything was published',
            // A pre-send roster lookup that times out, like the Solo chat
            // recipients refresh, before the message EVENT is signed.
            (session) => session
                .fetchHistory(
                  const NostrFilter(kinds: [39002]),
                  timeout: const Duration(milliseconds: 1),
                )
                .then((_) => session.publish(unsentEvent)),
            "Not sent. The relay didn't respond.",
            false,
          ),
          (
            'an unacknowledged publish',
            (session) => session.publish(
              unsentEvent,
              timeout: const Duration(milliseconds: 1),
            ),
            "Not confirmed. The relay didn't respond.",
            true,
          ),
          (
            'a connection lost before acknowledgement',
            (session) {
              final delivery = session.publish(unsentEvent);
              session.debugPauseNow();
              return delivery;
            },
            'Not confirmed. Connection lost.',
            true,
          ),
          (
            'a relay rejection',
            (_) => Future.error(Exception('restricted: not a member')),
            'Not sent: restricted: not a member',
            false,
          ),
          (
            'any other named error',
            (_) => Future.error(const FormatException('bad relay frame')),
            'Not sent: FormatException: bad relay frame',
            false,
          ),
          (
            'any other state error',
            (_) => Future.error(StateError('Relay session is disposed')),
            'Not sent: Relay session is disposed',
            false,
          ),
        ]) {
      testWidgets('reports $name as itself, not a community switch', (
        tester,
      ) async {
        final publishedEvents = <Map<String, dynamic>>[];
        late final RelaySessionNotifier session;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) => fail(session),
          ),
        );
        session = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        ).read(relaySessionProvider.notifier);
        session.debugAttachSocketForTest(
          _RecordingRelaySocket(
            publishedEvents,
            session.debugHandleSocketMessageForTest,
            beforeAcknowledged: (_) => Completer<void>().future,
          ),
        );

        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello');
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pump(const Duration(milliseconds: 10));
        await tester.pumpAndSettle();

        expect(find.widgetWithText(SnackBar, message), findsOneWidget);
        expect(
          publishedEvents.where((event) => event['id'] == unsentEvent.id),
          hasLength(publishes ? 1 : 0),
        );
        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          'hello',
        );
      });
    }

    testWidgets('smoothly resizes the text field when a new line is added', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'First line');
      await tester.pumpAndSettle();

      final heightMotion = find.byKey(
        const ValueKey('composer-text-height-motion'),
      );
      final animation = tester.widget<AnimatedSize>(heightMotion);
      expect(animation.duration, const Duration(milliseconds: 140));
      expect(animation.curve, Curves.easeOutCubic);
      final oneLineHeight = tester.getSize(heightMotion).height;

      await tester.enterText(
        find.byType(TextField),
        'First line\nSecond line\nThird line',
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 70));
      final midResizeHeight = tester.getSize(heightMotion).height;
      await tester.pumpAndSettle();
      final threeLineHeight = tester.getSize(heightMotion).height;

      expect(midResizeHeight, greaterThan(oneLineHeight));
      expect(midResizeHeight, lessThan(threeLineHeight));

      Future<double> heightAtLines(int lines) async {
        await tester.enterText(
          find.byType(TextField),
          List.filled(lines, 'Line').join('\n'),
        );
        await tester.pumpAndSettle();
        return tester.getSize(heightMotion).height;
      }

      final fiveLines = await heightAtLines(5);
      expect(fiveLines, greaterThan(threeLineHeight));
      expect(await heightAtLines(8), fiveLines);
      await tester.enterText(find.byType(TextField), 'Short');
      await tester.pumpAndSettle();
      expect(tester.getSize(heightMotion).height, oneLineHeight);
    });

    testWidgets('skips composer height motion when animations are disabled', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          disableAnimations: true,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      expect(find.byType(AnimatedSize), findsNothing);
      expect(
        find.byKey(const ValueKey('composer-text-height-motion')),
        findsOneWidget,
      );
    });

    testWidgets('attachment control responds while the composer is expanding', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await tester.tap(find.text('Message'));
        await tester.pump();
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        addTearDown(tester.view.reset);
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 80));
        await tester.tap(find.byTooltip('Add attachment').hitTestable());
        await tester.pumpAndSettle();

        expect(find.byKey(const ValueKey('attachment-menu')), findsOneWidget);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('a composer covered by another for the same conversation '
        'takes its text with the keys its mentions are bound to', (
      tester,
    ) async {
      final first = 'a' * 64;
      final second = 'b' * 64;
      List<String>? sent;
      Future<void> onSend(
        String content,
        List<String> mentions, {
        List<List<String>> mediaTags = const [],
      }) async {
        sent = mentions;
      }

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          members: [
            for (final key in [first, second])
              ChannelMember(
                pubkey: key,
                displayName: 'Scout',
                role: 'member',
                joinedAt: DateTime.utc(2026),
              ),
          ],
          channels: [_makeCurrentChannel()],
          onSend: onSend,
        ),
      );
      Finder scouts() => find.descendant(
        of: find.byKey(const ValueKey('mention-suggestions-popover')),
        matching: find.textContaining('Scout'),
      );
      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      List<String>? storedKeys() => container
          .read(composeDraftsProvider.notifier)
          .draftFor('channel-1')
          ?.mentions
          .map((m) => m.pubkey)
          .toList();

      // The first composer mentions one of two people named Scout.
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), '@');
      await tester.pumpAndSettle();
      await tester.tap(scouts().first);
      await tester.pumpAndSettle();
      expect(storedKeys(), [first]);

      // A second composer for the same conversation, such as the page a
      // notification opens, replaces it with the other Scout.
      final navigator = Navigator.of(tester.element(find.byType(ComposeBar)));
      unawaited(
        navigator.push<void>(
          MaterialPageRoute(
            builder: (_) => Scaffold(
              body: Align(
                alignment: Alignment.bottomCenter,
                child: ComposeBar(channelId: 'channel-1', onSend: onSend),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(_collapsedInput);
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField), '');
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField), '@');
      await tester.pumpAndSettle();
      await tester.tap(scouts().last);
      await tester.pumpAndSettle();
      final text =
          '${tester.widget<TextField>(find.byType(TextField)).controller!.text}'
          'hello';
      await tester.enterText(find.byType(TextField), text);
      await tester.pumpAndSettle();
      expect(storedKeys(), [second]);

      // Back on the first composer, the text it shows goes to that Scout.
      navigator.pop();
      await tester.pumpAndSettle();
      if (find.byType(TextField).evaluate().isEmpty) {
        await tester.tap(find.textContaining('@Scout').first);
        await tester.pumpAndSettle();
      }
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        text,
      );
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await tester.pumpAndSettle();
      expect(sent, [second]);
    });

    testWidgets('mounted composer does not carry draft text across an in-place '
        'identity switch', (tester) async {
      final keysA = nostr.Keys.generate();
      final keysB = nostr.Keys.generate();
      const relayUrl = 'http://localhost:3000';

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: MediaUploadService(
            baseUrl: relayUrl,
            nsec: keysA.nsec,
            pickGalleryImage: () async =>
                XFile.fromData(_pngBytes, name: 'identity-a.png'),
            pickGalleryVideo: () async => null,
          ),
          relayConfig: () => _SwitchableRelayConfigNotifier(
            RelayConfig(baseUrl: relayUrl, nsec: keysA.nsec),
          ),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      String? storedText(nostr.Keys keys) {
        final raw = _testPrefs.getString(
          'compose_drafts_v1:$relayUrl:${keys.public}',
        );
        if (raw == null) return null;
        final drafts = jsonDecode(raw) as List;
        if (drafts.isEmpty) return null;
        return (drafts.first as Map<String, dynamic>)['text'] as String?;
      }

      // Identity A types a draft; it persists into A's namespaced store.
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'identity A secret draft');
      await tester.pump();
      expect(storedText(keysA), 'identity A secret draft');
      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();
      expect(find.byTooltip('Remove attachment'), findsOneWidget);

      // Switch identity in place while the composer stays mounted.
      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      container
          .read(relayConfigProvider.notifier)
          .update(baseUrl: relayUrl, nsec: keysB.nsec);
      await tester.pumpAndSettle();

      // The mounted composer must not carry identity A's text forward.
      await _expandComposer(tester);
      final textField = tester.widget<TextField>(find.byType(TextField));
      expect(textField.controller!.text, isEmpty);
      expect(storedText(keysB), isNull);
      expect(find.byTooltip('Remove attachment'), findsNothing);
      expect(
        find.byKey(const ValueKey('compose-upload-progress')),
        findsNothing,
      );

      // Identity B's edits persist only into B's store; A's is untouched.
      await tester.enterText(find.byType(TextField), 'identity B text');
      await tester.pump();
      expect(storedText(keysB), 'identity B text');
      expect(storedText(keysA), 'identity A secret draft');

      // Switching back restores identity A's own draft into the composer.
      container
          .read(relayConfigProvider.notifier)
          .update(baseUrl: relayUrl, nsec: keysA.nsec);
      await tester.pumpAndSettle();
      expect(textField.controller!.text, 'identity A secret draft');
      expect(storedText(keysB), 'identity B text');

      // Text added to this draft from elsewhere, such as an unsent
      // notification reply, appears in the mounted composer, so the next
      // edit keeps it. Text added to another identity's store doesn't.
      final raw = _testPrefs.getString(
        'compose_drafts_v1:$relayUrl:${keysA.public}',
      )!;
      final draft = (jsonDecode(raw) as List).first as Map<String, dynamic>;
      final drafts = container.read(composeDraftsProvider.notifier);
      void append(nostr.Keys keys, String text) => drafts.append(
        config: RelayConfig(baseUrl: relayUrl, nsec: keys.nsec),
        key: draft['key'] as String,
        channelId: draft['channel_id'] as String,
        threadHeadId: draft['thread_head_id'] as String?,
        text: text,
      );
      append(keysB, 'reply for B');
      append(keysA, 'notification reply');
      await tester.pump();
      expect(
        textField.controller!.text,
        'identity A secret draft\n\nnotification reply',
      );
      await tester.enterText(
        find.byType(TextField),
        '${textField.controller!.text} continued',
      );
      await tester.pump();
      expect(
        storedText(keysA),
        'identity A secret draft\n\nnotification reply continued',
      );
      expect(storedText(keysB), 'identity B text\n\nreply for B');
    });

    testWidgets('inserts a community emoji at the cursor from the action row', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          customEmoji: const [
            CustomEmoji(shortcode: 'meow', url: 'https://example.com/meow.png'),
          ],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'hello world');
      final textField = tester.widget<TextField>(find.byType(TextField));
      textField.controller!.selection = const TextSelection.collapsed(
        offset: 6,
      );

      await tester.tap(find.byIcon(BuzzIcons.smilePlus));
      await tester.pumpAndSettle();
      await tester.tap(find.byIcon(BuzzIcons.sparkles));
      await tester.pump();
      await tester.tap(find.byTooltip(':meow:'));
      await tester.pumpAndSettle();

      expect(textField.controller!.text, 'hello :meow:world');
      expect(textField.controller!.selection.baseOffset, 12);
      expect(find.byType(TextField), findsOneWidget);
      expect(textField.focusNode!.hasFocus, isTrue);
    });

    testWidgets(
      'colon search replaces only the emoji token at the caret',
      (tester) async {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            overrides: [
              emojiDatasetOrEmptyProvider.overrideWithValue(
                const EmojiDataset(
                  categories: [],
                  nativeToShortcode: {'😄': 'smile'},
                  all: [
                    EmojiEntry(
                      id: 'smile',
                      name: 'Smile',
                      keywords: [],
                      native: '😄',
                      categoryId: 'people',
                    ),
                  ],
                ),
              ),
            ],
            customEmoji: const [
              CustomEmoji(
                shortcode: 'blob-prayge',
                url: 'https://example.com/blob.png',
              ),
            ],
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        final field = find.byType(TextField);
        final controller = tester.widget<TextField>(field).controller!;
        final panel = find.byKey(const ValueKey('emoji-suggestions-popover'));
        for (final text in [':', ':s', '10:30', 'https://']) {
          await tester.enterText(field, text);
          await tester.pump();
          expect(panel, findsNothing);
        }
        await tester.enterText(field, ':sm');
        await tester.pumpAndSettle();
        expect(
          find.descendant(of: panel, matching: find.text(':smile:')),
          findsOneWidget,
        );
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.pumpAndSettle();
        expect(controller.text, '😄');
        await tester.enterText(field, 'try :smile: later');
        controller.selection = const TextSelection.collapsed(offset: 7);
        await tester.pumpAndSettle();
        await tester.tap(
          find.descendant(of: panel, matching: find.text(':smile:')),
        );
        await tester.pumpAndSettle();
        expect(controller.text, 'try 😄 later');
        expect(controller.selection.extentOffset, 'try 😄'.length);
        await tester.enterText(field, 'try :blob-pr later');
        controller.selection = const TextSelection.collapsed(offset: 12);
        await tester.pumpAndSettle();
        await tester.tap(
          find.descendant(
            of: panel,
            matching: find.widgetWithText(ListTile, ':blob-prayge:').first,
          ),
        );
        await tester.pumpAndSettle();
        expect(controller.text, 'try :blob-prayge: later');
        expect(controller.selection.extentOffset, 17);
        expect(panel, findsNothing);
      },
      variant: TargetPlatformVariant({
        TargetPlatform.iOS,
        TargetPlatform.android,
      }),
    );

    testWidgets(
      'colon search ranks the palette once and starts no image requests',
      (tester) async {
        final mediaRequests = <Uri>[];
        final palette = _CountingCustomEmojiList([
          for (var i = 0; i < 30; i++)
            CustomEmoji(
              shortcode: 'blob-$i',
              url: 'https://example.com/blob-$i.gif',
            ),
        ]);
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            overrides: [
              emojiDatasetOrEmptyProvider.overrideWithValue(
                const EmojiDataset(
                  categories: [],
                  nativeToShortcode: {'😄': 'smile'},
                  all: [
                    EmojiEntry(
                      id: 'smile',
                      name: 'Smile',
                      keywords: [],
                      native: '😄',
                      categoryId: 'people',
                    ),
                  ],
                ),
              ),
              mediaHttpClientProvider.overrideWithValue(
                http_testing.MockClient((request) async {
                  mediaRequests.add(request.url);
                  return http.Response('', 404);
                }),
              ),
            ],
            customEmoji: palette,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        final field = find.byType(TextField);
        final panel = find.byKey(const ValueKey('emoji-suggestions-popover'));

        // The palette is indexed once, not ranked again per keystroke or
        // rebuilt for the next token.
        await tester.enterText(field, ':sm');
        await tester.pump();
        final iterations = palette.iterations;
        for (final text in [':smi', ':smil', ':smil ', ':smil :bl']) {
          await tester.enterText(field, text);
          await tester.pump();
        }
        expect(palette.iterations, iterations);

        // Uncached custom emoji show placeholders; typing fetches nothing.
        await tester.enterText(field, ':bl');
        await tester.pumpAndSettle();
        expect(
          find.descendant(of: panel, matching: find.text(':blob-0:')),
          findsOneWidget,
        );
        expect(
          find.descendant(of: panel, matching: find.byIcon(BuzzIcons.sparkles)),
          findsWidgets,
        );
        expect(mediaRequests, isEmpty);

        // An emoji another surface already downloaded shows its image, and
        // the row reads its shortcode once.
        final container = ProviderScope.containerOf(tester.element(field));
        container
            .read(customEmojiBytesCacheProvider)
            .remember('https://example.com/blob-0.gif', _decodablePngBytes);
        await tester.enterText(field, ':blo');
        await tester.pumpAndSettle();
        final firstRow = find.descendant(
          of: panel,
          matching: find.widgetWithText(ListTile, ':blob-0:'),
        );
        final preview = find.descendant(
          of: firstRow,
          matching: find.byType(Image),
        );
        expect(preview, findsOneWidget);
        await tester.runAsync(
          () => precacheImage(
            tester.widget<Image>(preview).image,
            tester.element(preview),
          ),
        );
        await tester.pump();
        expect(
          tester
              .widget<RawImage>(
                find.descendant(of: firstRow, matching: find.byType(RawImage)),
              )
              .image,
          isNotNull,
        );
        expect(tester.getSemantics(firstRow), isSemantics(label: ':blob-0:'));
        expect(mediaRequests, isEmpty);
      },
    );

    testWidgets('iOS hides colon suggestions with the keyboard', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      try {
        var outsideTaps = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            overrides: [
              emojiDatasetOrEmptyProvider.overrideWithValue(
                const EmojiDataset(
                  categories: [],
                  nativeToShortcode: {'😄': 'smile'},
                  all: [
                    EmojiEntry(
                      id: 'smile',
                      name: 'Smile',
                      keywords: [],
                      native: '😄',
                      categoryId: 'people',
                    ),
                  ],
                ),
              ),
            ],
            wrapPage: (page) => Column(
              children: [
                SafeArea(
                  child: TextButton(
                    onPressed: () => outsideTaps += 1,
                    child: const Text('Outside'),
                  ),
                ),
                Expanded(child: page),
              ],
            ),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        final field = find.byType(TextField);
        await tester.enterText(field, ':sm');
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('emoji-suggestions-popover')),
          findsOneWidget,
        );

        // An outside tap dismisses the query, and a notify without an edit,
        // such as new channel names, does not bring it back.
        await tester.tap(find.text('Outside'));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('emoji-suggestions-popover')),
          findsNothing,
        );
        final container = ProviderScope.containerOf(tester.element(field));
        (container.read(channelsProvider.notifier) as _FakeChannelsNotifier)
            .replaceChannels([
              Channel(
                id: 'general',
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
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('emoji-suggestions-popover')),
          findsNothing,
        );

        await tester.enterText(field, ':smi');
        await tester.pumpAndSettle();
        tester.widget<TextField>(field).focusNode!.unfocus();
        await tester.pumpAndSettle();
        expect(find.text('No matching results'), findsNothing);
        final tapsBefore = outsideTaps;
        await tester.tap(find.text('Outside'));
        await tester.pumpAndSettle();
        expect(outsideTaps, tapsBefore + 1);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('formatting a colon token closes its suggestions', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        final sent = <String>[];
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            overrides: [
              emojiDatasetOrEmptyProvider.overrideWithValue(
                const EmojiDataset(
                  categories: [],
                  nativeToShortcode: {'😄': 'smile'},
                  all: [
                    EmojiEntry(
                      id: 'smile',
                      name: 'Smile',
                      keywords: [],
                      native: '😄',
                      categoryId: 'people',
                    ),
                  ],
                ),
              ),
            ],
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {
                  sent.add(content);
                },
          ),
        );
        await _expandComposer(tester);
        final field = find.byType(TextField);
        final panel = find.byKey(const ValueKey('emoji-suggestions-popover'));
        await tester.enterText(field, ':sm');
        await tester.pumpAndSettle();
        expect(panel, findsOneWidget);

        tester.widget<TextField>(field).controller!.selection =
            const TextSelection(baseOffset: 0, extentOffset: 3);
        await tester.pump();
        await _formatAndroidSelection(tester, 'Bold');
        expect(panel, findsNothing);

        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();
        expect(sent, hasLength(1));
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('iOS measures each character only of shorter drafts', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        Future<List<int>> sentSelectionRectCounts(String text) async {
          tester.testTextInput.log.clear();
          await tester.enterText(find.byType(TextField), text);
          await tester.pump();
          await tester.pump();
          return [
            for (final call in tester.testTextInput.log)
              if (call.method == 'TextInput.setSelectionRects')
                (call.arguments as List).length,
          ];
        }

        // The keyboard trackpad's two-finger selection uses these rectangles.
        expect(await sentSelectionRectCounts('abc def ghi'), [11]);
        // Measuring a long draft one character at a time froze the app, so
        // iOS gets no rectangles, and drops the ones from the shorter draft.
        expect(
          await sentSelectionRectCounts('a' * (stylusHandwritingMaxLength + 1)),
          [0],
        );
        expect(await sentSelectionRectCounts('abc def'), [7]);
        expect(
          await sentSelectionRectCounts('a' * (stylusHandwritingMaxLength + 1)),
          [0],
        );
        // Flutter skips a list equal to the last one it sent, so iOS has no
        // rectangles back at the identical draft until the next edit.
        expect(await sentSelectionRectCounts('abc def'), isEmpty);
        expect(await sentSelectionRectCounts('abc def g'), [9]);

        // iOS holds rectangles only for the focused field, which may be
        // another one, so a draft crossing the cutoff without focus sends none.
        final controller = tester
            .widget<TextField>(find.byType(TextField))
            .controller!;
        FocusManager.instance.primaryFocus?.unfocus();
        await tester.pump();
        tester.testTextInput.log.clear();
        controller.text = 'a' * (stylusHandwritingMaxLength + 1);
        await tester.pump();
        await tester.pump();
        expect(
          tester.testTextInput.log.map((call) => call.method),
          isNot(contains('TextInput.setSelectionRects')),
        );
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('iOS closes a Scribble writing gap when a draft gets long', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        Future<void> sendScribble(
          String method, [
          List<Object> size = const [],
        ]) => tester.binding.defaultBinaryMessenger.handlePlatformMessage(
          SystemChannels.textInput.name,
          SystemChannels.textInput.codec.encodeMethodCall(
            MethodCall('TextInputClient.$method', <Object>[-1, ...size]),
          ),
          (_) {},
        );
        bool hasWritingGap() {
          var found = false;
          tester
              .state<EditableTextState>(find.byType(EditableText))
              .renderEditable
              .text
              ?.visitChildren((span) {
                found = found || span is WidgetSpan;
                return !found;
              });
          return found;
        }

        await tester.enterText(find.byType(TextField), 'abc');
        await tester.pump();
        await sendScribble('insertTextPlaceholder', [300, 0]);
        await tester.pump();
        expect(hasWritingGap(), isTrue);

        // Pencil writing pushes the draft past the cutoff while the gap is
        // open. Flutter ignores iOS closing the gap once handwriting is off,
        // so a gap left open would stay in the draft.
        await tester.enterText(
          find.byType(TextField),
          'a' * (stylusHandwritingMaxLength + 1),
        );
        await tester.pump();
        expect(hasWritingGap(), isFalse);
        await sendScribble('removeTextPlaceholder');
        await tester.enterText(find.byType(TextField), 'abc');
        await tester.pump();
        expect(hasWritingGap(), isFalse);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('Android starts stylus handwriting in a long draft', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      final scribeCalls = <String>[];
      tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.scribe,
        (call) async {
          scribeCalls.add(call.method);
          return call.method == 'Scribe.isFeatureAvailable' ? true : null;
        },
      );
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        await tester.enterText(
          find.byType(TextField),
          'a' * (stylusHandwritingMaxLength + 1),
        );
        await tester.pump();
        // The keyboard inset covers the field's lower half.
        await tester.tapAt(
          tester.getTopLeft(find.byType(EditableText)) + const Offset(8, 8),
          kind: PointerDeviceKind.stylus,
        );
        await tester.pump(const Duration(milliseconds: 500));
        expect(scribeCalls, contains('Scribe.startStylusHandwriting'));
      } finally {
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          SystemChannels.scribe,
          null,
        );
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('iOS selection handles resize a draft with the system menu', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            supportsShowingSystemContextMenu: true,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'abc def ghi');
        await tester.pump();

        final editableState = tester.state<EditableTextState>(
          find.byType(EditableText),
        );
        final renderEditable = editableState.renderEditable;
        Offset textPosition(int offset) {
          final point = renderEditable
              .getEndpointsForSelection(TextSelection.collapsed(offset: offset))
              .single;
          return renderEditable.localToGlobal(point.point) - const Offset(0, 2);
        }

        final wordPosition = textPosition(5);
        await tester.tapAt(wordPosition, pointer: 7);
        await tester.pump(const Duration(milliseconds: 50));
        await tester.tapAt(wordPosition, pointer: 7);
        await tester.pumpAndSettle();

        final controller = tester
            .widget<TextField>(find.byType(TextField))
            .controller!;
        expect(
          tester
              .widget<TextField>(find.byType(TextField))
              .magnifierConfiguration,
          same(TextMagnifierConfiguration.disabled),
        );
        expect(
          controller.selection,
          const TextSelection(baseOffset: 4, extentOffset: 7),
        );

        final contextMenuBuilder = tester
            .widget<TextField>(find.byType(TextField))
            .contextMenuBuilder;
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        (container.read(channelsProvider.notifier) as _FakeChannelsNotifier)
            .notifyWithCopy();
        await tester.pump();
        expect(
          tester.widget<TextField>(find.byType(TextField)).contextMenuBuilder,
          same(contextMenuBuilder),
        );
        expect(tester.takeException(), isNull);

        final endpoint = renderEditable
            .getEndpointsForSelection(controller.selection)
            .last;
        final gesture = await tester.startGesture(
          renderEditable.localToGlobal(endpoint.point),
          pointer: 7,
        );
        await tester.pump();
        await gesture.moveTo(textPosition(11));
        await tester.pump();
        await gesture.up();
        await tester.pump();

        expect(controller.selection.baseOffset, 4);
        expect(controller.selection.extentOffset, 11);
        expect(tester.takeException(), isNull);
      } finally {
        await tester.pumpWidget(const SizedBox.shrink());
        tester.view.reset();
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('composer controls use selection haptics', (tester) async {
      final hapticCalls = <MethodCall>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(SystemChannels.platform, (call) async {
            if (call.method == 'HapticFeedback.vibrate') {
              hapticCalls.add(call);
            }
            return null;
          });
      addTearDown(
        () => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(SystemChannels.platform, null),
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      await _expandComposer(tester);
      hapticCalls.clear();

      await tester.tap(find.byTooltip('Add attachment'));
      await tester.pumpAndSettle();

      expect(hapticCalls, hasLength(1));
      expect(
        hapticCalls.every(
          (call) => call.arguments == 'HapticFeedbackType.selectionClick',
        ),
        isTrue,
      );
    });

    testWidgets('composer suggestions use the shared popover treatment', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          channels: [_makeChannel(name: 'general', channelType: 'stream')],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), '#');
      await tester.pumpAndSettle();

      final surface = find.byKey(const ValueKey('channel-suggestions-popover'));
      final material = tester.widget<Material>(surface);
      final shape = material.shape! as RoundedRectangleBorder;
      expect(shape.borderRadius, BorderRadius.circular(Radii.popover));
      expect(shape.side.color, Colors.black.withValues(alpha: 0.04));
      expect(material.elevation, appPopoverElevation);
      expect(
        material.shadowColor,
        appPopoverShadowColor(tester.element(surface)),
      );
      expect(
        tester.widget<Text>(find.text('general')).style?.fontFamily,
        'Inter',
      );
    });

    testWidgets('shows cached member mentions before the refresh completes', (
      tester,
    ) async {
      final pendingMembers = Completer<List<ChannelMember>>();
      addTearDown(() {
        if (!pendingMembers.isCompleted) pendingMembers.complete(const []);
      });
      // Valid fixture keys whose npub encodings were verified against the
      // NIP-19 codec independently of the code under test.
      const a11ce =
          'a11ce00000000000000000000000000000000000000000000000000000000000';
      const b0b =
          'b0b0000000000000000000000000000000000000000000000000000000000000';
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          membersFuture: pendingMembers.future,
          cachedMembers: [
            ChannelMember(
              pubkey: 'a' * 64,
              role: 'member',
              joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
              displayName: 'Alice',
            ),
            ChannelMember(
              pubkey: a11ce,
              role: 'member',
              joinedAt: DateTime.fromMillisecondsSinceEpoch(2000),
            ),
            ChannelMember(
              pubkey: b0b,
              role: 'member',
              joinedAt: DateTime.fromMillisecondsSinceEpoch(3000),
              displayName: 'Carol',
            ),
          ],
          channels: [_makeCurrentChannel()],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), '@');
      await tester.pump();

      expect(pendingMembers.isCompleted, isFalse);
      expect(
        find.byKey(const ValueKey('mention-suggestions-popover')),
        findsOneWidget,
      );
      expect(find.text('Alice'), findsOneWidget);
      // The unnamed member renders its compact npub label, but its avatar
      // initial stays keyed to the hex public key — never the `N` the npub
      // label starts with. A named member keeps its authored initial even
      // though its key would render `B`.
      expect(find.text(shortPubkey(a11ce)), findsOneWidget);
      expect(_suggestionAvatarInitial(tester, shortPubkey(a11ce)), 'A');
      expect(_suggestionAvatarInitial(tester, 'Carol'), 'C');
    });

    group('portable mention rules', () {
      Future<TextEditingController> pumpMembers(
        WidgetTester tester,
        List<String> names, {
        Future<List<UserProfile>> Function(String query)? searchPeople,
      }) async {
        final members = [
          for (var i = 0; i < names.length; i++)
            ChannelMember(
              pubkey: '${i + 1}' * 64,
              role: 'member',
              joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
              displayName: names[i],
            ),
        ];
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            membersFuture: Future.value(members),
            cachedMembers: members,
            channels: [_makeCurrentChannel()],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
            // No directory people unless a test supplies them.
            searchPeople: searchPeople ?? (_) async => const [],
          ),
        );
        await _expandComposer(tester);
        return tester.widget<TextField>(find.byType(TextField)).controller!;
      }

      // Let the debounced directory search finish before teardown.
      Future<void> settleSearch(WidgetTester tester) =>
          tester.pump(mentionSearchDebounce * 2);

      Finder popover() =>
          find.byKey(const ValueKey('mention-suggestions-popover'));

      testWidgets('Space after an exact, unique name selects it', (
        tester,
      ) async {
        final controller = await pumpMembers(tester, ['Alice', 'Bob']);
        await tester.enterText(find.byType(TextField), 'hi @alice');
        await tester.pump();
        expect(popover(), findsOneWidget);
        await tester.enterText(find.byType(TextField), 'hi @alice ');
        await tester.pump();

        expect(controller.text, 'hi @Alice ');
        expect(popover(), findsNothing);
        await settleSearch(tester);
      });

      testWidgets('Space is a plain space when a longer name continues', (
        tester,
      ) async {
        final controller = await pumpMembers(tester, ['Alice', 'Alice Smith']);
        await tester.enterText(find.byType(TextField), '@alice');
        await tester.pump();
        await tester.enterText(find.byType(TextField), '@alice ');
        await tester.pump();

        // Not selected: another name starts with the query plus a space.
        expect(controller.text, '@alice ');
        await tester.enterText(find.byType(TextField), '@alice s');
        await tester.pump();
        expect(find.text('Alice Smith'), findsOneWidget);
        expect(find.text('Alice'), findsNothing);
        // Close the chooser so its pending search is dropped.
        await tester.enterText(find.byType(TextField), '');
        await settleSearch(tester);
      });

      testWidgets('a query that continues no name is prose', (tester) async {
        await pumpMembers(tester, ['Alice Smith']);
        await tester.enterText(find.byType(TextField), '@alice sm');
        await tester.pump();
        expect(popover(), findsOneWidget);
        await tester.enterText(find.byType(TextField), '@alice said');
        await tester.pump();
        expect(popover(), findsNothing);
        await settleSearch(tester);
      });

      const maryJane = UserProfile(
        pubkey:
            'ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
        displayName: 'Mary Jane',
      );

      testWidgets('a failed multi-word search keeps its error and retry', (
        tester,
      ) async {
        var attempts = 0;
        await pumpMembers(
          tester,
          ['Alice'],
          searchPeople: (query) async {
            attempts++;
            if (attempts == 1) throw StateError('relay down');
            return [maryJane];
          },
        );
        await tester.enterText(find.byType(TextField), '@Mary J');
        await tester.pump();
        await settleSearch(tester);
        expect(
          find.byKey(const ValueKey('mention-search-error')),
          findsOneWidget,
        );
        expect(find.text('Mary Jane'), findsNothing);

        await tester.tap(find.text('Retry'));
        await tester.pump();
        await settleSearch(tester);
        expect(
          find.byKey(const ValueKey('mention-search-error')),
          findsNothing,
        );
        expect(find.text('Mary Jane'), findsOneWidget);
      });

      testWidgets('a multi-word query still finds a directory person', (
        tester,
      ) async {
        await pumpMembers(
          tester,
          ['Alice'],
          searchPeople: (query) async =>
              query == 'Mary J' ? [maryJane] : const [],
        );
        await tester.enterText(find.byType(TextField), '@Mary J');
        await tester.pump();
        // No known name continues the query yet, so no rows show.
        expect(popover(), findsNothing);
        await settleSearch(tester);
        expect(popover(), findsOneWidget);
        expect(find.text('Mary Jane'), findsOneWidget);
      });

      testWidgets('a late directory person does not move the shown rows', (
        tester,
      ) async {
        const saba = UserProfile(
          pubkey:
              'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee',
          displayName: 'Saba Saba',
        );
        await pumpMembers(tester, [
          'Sam',
        ], searchPeople: (query) async => query == 'S' ? [saba] : const []);
        await tester.enterText(find.byType(TextField), '@S');
        await tester.pump();
        expect(find.text('Saba Saba'), findsNothing);
        final samTop = tester.getTopLeft(find.text('Sam')).dy;
        final height = tester.getSize(popover()).height;

        await settleSearch(tester);
        expect(find.text('Saba Saba'), findsOneWidget);
        // The late row filled reserved space: nothing shown moved.
        expect(tester.getTopLeft(find.text('Sam')).dy, closeTo(samTop, 0.1));
        expect(tester.getSize(popover()).height, height);
      });

      testWidgets('a cached query\'s refresh does not move the shown rows', (
        tester,
      ) async {
        const saba = UserProfile(
          pubkey:
              'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee',
          displayName: 'Saba Saba',
        );
        var searches = 0;
        await pumpMembers(
          tester,
          ['Sam'],
          searchPeople: (query) async =>
              query == 'S' && searches++ > 0 ? [saba] : const [],
        );
        await tester.enterText(find.byType(TextField), '@S');
        await tester.pump();
        await settleSearch(tester);
        expect(find.text('Saba Saba'), findsNothing);
        await tester.enterText(find.byType(TextField), '');
        await tester.pump();

        // A new opening shows the cached page at once, then refreshes.
        await tester.enterText(find.byType(TextField), '@S');
        await tester.pump();
        expect(find.text('Saba Saba'), findsNothing);
        await tester.pump(const Duration(milliseconds: 150));
        final samTop = tester.getTopLeft(find.text('Sam')).dy;
        final height = tester.getSize(popover()).height;

        await settleSearch(tester);
        expect(find.text('Saba Saba'), findsOneWidget);
        expect(tester.getTopLeft(find.text('Sam')).dy, closeTo(samTop, 0.1));
        expect(tester.getSize(popover()).height, height);
      });

      testWidgets(
        'a short landscape view keeps the reserved chooser on screen',
        (tester) async {
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = const Size(844, 390);
          tester.view.viewInsets = const FakeViewPadding(bottom: 170);
          addTearDown(tester.view.reset);
          await pumpMembers(tester, ['Sam']);
          await tester.enterText(find.byType(TextField), '@S');
          await tester.pump();

          // The search is still running, so the chooser reserves its height,
          // but no more than fits above the composer.
          expect(
            find.byKey(const ValueKey('mention-search-progress')),
            findsOneWidget,
          );
          final sam = tester.getRect(find.widgetWithText(ListTile, 'Sam'));
          expect(sam.top, greaterThanOrEqualTo(0));
          expect(tester.getRect(popover()).top, greaterThanOrEqualTo(0));
          await tester.tap(find.text('Sam'));
          await tester.pump();
          expect(find.textContaining('@Sam'), findsWidgets);
          await settleSearch(tester);
        },
      );

      testWidgets('the chooser shows at most three rows, then scrolls', (
        tester,
      ) async {
        final people = [
          for (final (i, name) in ['Saba', 'Sage', 'Sasha', 'Selma'].indexed)
            UserProfile(pubkey: '${'a' * 63}$i', displayName: '$name Person'),
        ];
        await pumpMembers(tester, [
          'Sam',
        ], searchPeople: (query) async => query == 'S' ? people : const []);
        await tester.enterText(find.byType(TextField), '@S');
        await tester.pump();
        await settleSearch(tester);
        final row = tester.getSize(
          find.widgetWithText(ListTile, 'Saba Person'),
        );
        expect(tester.getSize(popover()).height, row.height * 3 + Grid.xxs * 2);
      });

      testWidgets('a running search shows a progress bar on the chooser', (
        tester,
      ) async {
        final progress = find.byKey(const ValueKey('mention-search-progress'));
        await pumpMembers(tester, ['Sam']);
        await tester.enterText(find.byType(TextField), '@S');
        await tester.pump();
        expect(progress, findsOneWidget);
        expect(tester.getTopLeft(progress).dy, tester.getTopLeft(popover()).dy);
        await settleSearch(tester);
        expect(progress, findsNothing);
      });

      testWidgets('a DM finds directory people too, marked not in DM', (
        tester,
      ) async {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            membersFuture: Future.value(const <ChannelMember>[]),
            channels: [_makeCurrentChannel(channelType: 'dm')],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
            searchPeople: (query) async =>
                query == 'Mary J' ? [maryJane] : const [],
          ),
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), '@Mary J');
        await tester.pump();
        await settleSearch(tester);
        expect(popover(), findsOneWidget);
        expect(find.text('Mary Jane'), findsOneWidget);
        expect(find.text('not in conversation'), findsOneWidget);
      });

      testWidgets('@ opens after an opening bracket', (tester) async {
        await pumpMembers(tester, ['Alice']);
        await tester.enterText(find.byType(TextField), 'see (@al');
        await tester.pump();
        expect(popover(), findsOneWidget);
        await tester.enterText(find.byType(TextField), 'mail@al');
        await tester.pump();
        expect(popover(), findsNothing);
        await settleSearch(tester);
      });
    });

    group('hardware keyboard', () {
      final sent = <String>[];
      Future<TextEditingController> pumpComposer(
        WidgetTester tester, {
        FocusNode? focusNode,
        Future<List<ChannelMember>>? membersFuture,
        Future<List<UserProfile>> Function(String query)? searchPeople,
      }) async {
        sent.clear();
        final members = [
          for (final (i, name) in ['Alice', 'Bob'].indexed)
            ChannelMember(
              pubkey: '${i + 1}' * 64,
              role: 'member',
              joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
              displayName: name,
            ),
        ];
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            membersFuture: membersFuture ?? Future.value(members),
            cachedMembers: members,
            channels: [_makeCurrentChannel()],
            focusNode: focusNode,
            onSend: (content, _, {mediaTags = const <List<String>>[]}) async {
              sent.add(content);
            },
            searchPeople: searchPeople ?? (_) async => const [],
          ),
        );
        await _expandComposer(tester);
        return tester.widget<TextField>(find.byType(TextField)).controller!;
      }

      Finder popover() =>
          find.byKey(const ValueKey('mention-suggestions-popover'));

      // Android IMEs may send KEYCODE_ENTER (66) with scan code zero.
      // Flutter maps it onto the Android physical-key plane, not USB Enter.
      // The caller sets the Android platform override.
      Future<void> sendAndroidImeEnter(WidgetTester tester) async {
        for (final down in [true, false]) {
          tester.binding.platformDispatcher.onKeyData!(
            ui.KeyData(
              type: down ? ui.KeyEventType.down : ui.KeyEventType.up,
              physical: 0x1100000042,
              logical: LogicalKeyboardKey.enter.keyId,
              timeStamp: Duration.zero,
              character: null,
              synthesized: false,
            ),
          );
          await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
            SystemChannels.keyEvent.name,
            SystemChannels.keyEvent.codec.encodeMessage({
              'type': down ? 'keydown' : 'keyup',
              'keymap': 'android',
              'keyCode': 66,
              'scanCode': 0,
              'metaState': 0,
              'flags': 2,
              'source': 257,
              'deviceId': -1,
            }),
            (_) {},
          );
        }
      }

      testWidgets('desktop formatting chords wrap the selection', (
        tester,
      ) async {
        final controller = await pumpComposer(tester);
        for (final (keys, expected) in [
          ([LogicalKeyboardKey.keyB], '**hi**'),
          ([LogicalKeyboardKey.keyI], '_hi_'),
          ([LogicalKeyboardKey.shiftLeft, LogicalKeyboardKey.keyX], '~~hi~~'),
          ([LogicalKeyboardKey.keyE], '`hi`'),
          ([LogicalKeyboardKey.shiftLeft, LogicalKeyboardKey.keyC], '`hi`'),
          (
            [LogicalKeyboardKey.altLeft, LogicalKeyboardKey.keyC],
            '```\nhi\n```',
          ),
        ]) {
          await tester.enterText(find.byType(TextField), 'hi');
          controller.selection = const TextSelection(
            baseOffset: 0,
            extentOffset: 2,
          );
          await tester.pump();
          // The test platform is Android, so Mod is Control.
          await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
          for (final key in keys.take(keys.length - 1)) {
            await tester.sendKeyDownEvent(key);
          }
          await tester.sendKeyEvent(keys.last);
          for (final key in keys.take(keys.length - 1).toList().reversed) {
            await tester.sendKeyUpEvent(key);
          }
          await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
          await tester.pump();
          expect(controller.text, expected, reason: '$keys');
        }
        // Command is not Mod off Apple platforms; it leaves the draft alone.
        await tester.enterText(find.byType(TextField), 'hi');
        controller.selection = const TextSelection(
          baseOffset: 0,
          extentOffset: 2,
        );
        await tester.sendKeyDownEvent(LogicalKeyboardKey.metaLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyB);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.metaLeft);
        await tester.pump();
        expect(controller.text, 'hi');
        expect(sent, isEmpty);
      });

      testWidgets('Tab and Enter accept the top mention suggestion', (
        tester,
      ) async {
        final controller = await pumpComposer(tester);
        await tester.enterText(find.byType(TextField), 'hi @a');
        await tester.pump();
        expect(popover(), findsOneWidget);

        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.pump();

        expect(controller.text, 'hi @Alice ');
        expect(popover(), findsNothing);

        await tester.enterText(find.byType(TextField), 'yo @b');
        await tester.pump();
        expect(popover(), findsOneWidget);

        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pump();

        expect(controller.text, 'yo @Bob ');
        expect(sent, isEmpty);
        expect(popover(), findsNothing);
        await tester.pump(mentionSearchDebounce * 2);
      });

      testWidgets(
        'keyboard suggestion acceptance and send use selection haptics',
        (tester) async {
          final calls = <Object?>[];
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
              .setMockMethodCallHandler(SystemChannels.platform, (call) async {
                if (call.method == 'HapticFeedback.vibrate') {
                  calls.add(call.arguments);
                }
                return null;
              });
          addTearDown(
            () => TestDefaultBinaryMessengerBinding
                .instance
                .defaultBinaryMessenger
                .setMockMethodCallHandler(SystemChannels.platform, null),
          );
          final controller = await pumpComposer(tester);
          calls.clear();
          for (final (draft, key, expected) in [
            ('hi @a', LogicalKeyboardKey.tab, 'hi @Alice '),
            ('yo @b', LogicalKeyboardKey.enter, 'yo @Bob '),
            ('#cur', LogicalKeyboardKey.tab, '#current '),
            ('hello', LogicalKeyboardKey.enter, ''),
          ]) {
            await tester.enterText(find.byType(TextField), draft);
            await tester.pump();
            calls.clear();
            await tester.sendKeyEvent(key);
            await tester.pump();
            expect(controller.text, expected);
            expect(calls, ['HapticFeedbackType.selectionClick'], reason: draft);
          }
          for (final draft in ['', '   ']) {
            await tester.enterText(find.byType(TextField), draft);
            await tester.pump();
            calls.clear();
            for (final key in [
              LogicalKeyboardKey.enter,
              LogicalKeyboardKey.numpadEnter,
            ]) {
              await tester.sendKeyEvent(key);
              await tester.pump();
              expect(controller.text, draft);
              expect(calls, isEmpty, reason: 'disabled send: $draft / $key');
              expect(sent, ['hello']);
            }
          }
          await tester.pump(mentionSearchDebounce * 2);
        },
      );

      testWidgets('a picker with no selectable row consumes Tab and Enter', (
        tester,
      ) async {
        final controller = await pumpComposer(
          tester,
          searchPeople: (_) async => throw StateError('relay down'),
        );
        await tester.enterText(find.byType(TextField), 'hi @zz');
        await tester.pump();
        await tester.pump(mentionSearchDebounce * 2);
        await tester.pump();
        expect(
          find.byKey(const ValueKey('mention-search-error')),
          findsOneWidget,
        );

        for (final key in [LogicalKeyboardKey.enter, LogicalKeyboardKey.tab]) {
          await tester.sendKeyEvent(key);
          await tester.pumpAndSettle();
          expect(controller.text, 'hi @zz', reason: '$key');
          expect(sent, isEmpty, reason: '$key');
        }
      });

      testWidgets('Enter that is not a plain hardware Enter skips the picker', (
        tester,
      ) async {
        final controller = await pumpComposer(tester);
        await tester.enterText(find.byType(TextField), 'hi @a');
        await tester.pump();
        expect(popover(), findsOneWidget);

        for (final modifier in [
          LogicalKeyboardKey.shiftLeft,
          LogicalKeyboardKey.controlLeft,
          LogicalKeyboardKey.altLeft,
          LogicalKeyboardKey.metaLeft,
        ]) {
          await tester.sendKeyDownEvent(modifier);
          await tester.sendKeyEvent(LogicalKeyboardKey.enter);
          await tester.sendKeyUpEvent(modifier);
          await tester.pump();
          expect(controller.text, 'hi @a', reason: '$modifier');
        }

        controller.value = controller.value.copyWith(
          composing: const TextRange(start: 3, end: 5),
        );
        await tester.pump();
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pump();
        expect(controller.text, 'hi @a', reason: 'active composition');
        controller.clearComposing();
        await tester.pump();

        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        try {
          await sendAndroidImeEnter(tester);
          await tester.pump();
          expect(controller.text, 'hi @a', reason: 'Android IME Return');
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
        expect(sent, isEmpty);
        expect(popover(), findsOneWidget);
        controller.value = controller.value.copyWith(
          composing: const TextRange(start: 3, end: 5),
        );
        await tester.pump();
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.pump();
        expect(controller.text, 'hi @a', reason: 'Tab during composition');
        expect(sent, isEmpty);
        await tester.pump(mentionSearchDebounce * 2);
      });

      testWidgets(
        'attachment menu blocks keyboard sending and suggestion acceptance',
        (tester) async {
          final previousPlatform = debugDefaultTargetPlatformOverride;
          debugDefaultTargetPlatformOverride = TargetPlatform.android;
          try {
            final focus = FocusNode();
            addTearDown(focus.dispose);
            final controller = await pumpComposer(tester, focusNode: focus);
            await tester.enterText(find.byType(TextField), 'hi @a');
            await tester.pumpAndSettle();
            expect(popover(), findsOneWidget);

            await _openAttachmentMenu(tester);
            expect(popover(), findsNothing);
            expect(find.text('Files'), findsOneWidget);
            expect(focus.hasFocus, isTrue);

            for (final key in [
              LogicalKeyboardKey.enter,
              LogicalKeyboardKey.numpadEnter,
              LogicalKeyboardKey.tab,
            ]) {
              await tester.sendKeyEvent(key);
              await tester.pump();
              expect(controller.text, 'hi @a', reason: '$key');
              expect(sent, isEmpty, reason: '$key');
            }
            await tester.pumpWidget(const SizedBox.shrink());
            await tester.pumpAndSettle();
          } finally {
            debugDefaultTargetPlatformOverride = previousPlatform;
          }
        },
      );

      for (final modifier in [
        LogicalKeyboardKey.controlLeft,
        LogicalKeyboardKey.altLeft,
        LogicalKeyboardKey.metaLeft,
      ]) {
        testWidgets(
          'modified Tab leaves the picker draft unchanged ($modifier)',
          (tester) async {
            final controller = await pumpComposer(tester);
            await tester.enterText(find.byType(TextField), 'hi @a');
            await tester.pump();
            expect(popover(), findsOneWidget);
            await tester.sendKeyDownEvent(modifier);
            await tester.sendKeyEvent(LogicalKeyboardKey.tab);
            await tester.sendKeyUpEvent(modifier);
            await tester.pump();
            expect(controller.text, 'hi @a');
            expect(sent, isEmpty);
            await tester.pump(mentionSearchDebounce * 2);
          },
        );
      }

      testWidgets(
        'native attachment popover owns Tab and Enter until dismissal',
        (tester) async {
          final previousPlatform = debugDefaultTargetPlatformOverride;
          debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
          var presentCalls = 0;
          _setMockNativeAttachmentPopoverHandler((call) async {
            if (call.method == 'isSupported') return true;
            if (call.method == 'present') {
              presentCalls += 1;
              return true;
            }
            return null;
          });
          try {
            final controller = await pumpComposer(tester);
            await tester.enterText(find.byType(TextField), 'hi @a');
            await tester.pumpAndSettle();
            expect(popover(), findsOneWidget);
            await _tapComposerControl(tester, 'Attachments');
            await tester.pumpAndSettle();
            expect(presentCalls, 1);
            // Native presentation hides the software keyboard. Exercise keys
            // reaching Flutter while the popover still owns input.
            tester
                .widget<TextField>(find.byType(TextField))
                .focusNode!
                .requestFocus();
            // Opening attachments intentionally dismisses the old suggestions.
            // Recreate a query to test ownership of a fresh keyboard event.
            controller.value = const TextEditingValue(
              text: 'hi @al',
              selection: TextSelection.collapsed(offset: 6),
            );
            await tester.pumpAndSettle();
            for (final key in [
              LogicalKeyboardKey.tab,
              LogicalKeyboardKey.enter,
            ]) {
              await tester.sendKeyEvent(key);
              await tester.pump();
              expect(controller.text, 'hi @al', reason: '$key');
              expect(sent, isEmpty);
            }
            await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
            await tester.sendKeyEvent(LogicalKeyboardKey.tab);
            await tester.pump();
            expect(controller.text, 'hi @Alice ');
          } finally {
            await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
            await tester.pumpWidget(const SizedBox.shrink());
            await tester.pumpAndSettle();
            _setMockNativeAttachmentPopoverHandler(null);
            debugDefaultTargetPlatformOverride = previousPlatform;
          }
        },
      );

      testWidgets('keyboard actions follow query changes before a frame', (
        tester,
      ) async {
        for (final key in [LogicalKeyboardKey.tab, LogicalKeyboardKey.enter]) {
          final controller = await pumpComposer(tester);
          await tester.enterText(find.byType(TextField), 'hi @a');
          await tester.pump();
          controller.value = const TextEditingValue(
            text: 'edited',
            selection: TextSelection.collapsed(offset: 6),
          );
          await tester.sendKeyEvent(key);
          await tester.pump();
          expect(
            controller.text,
            key == LogicalKeyboardKey.tab ? 'edited' : '',
          );
          expect(sent, key == LogicalKeyboardKey.tab ? isEmpty : ['edited']);
          await tester.pump(mentionSearchDebounce * 2);
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();
        }
      });

      testWidgets('native emoji picker owns keyboard input until dismissal', (
        tester,
      ) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        const channel = MethodChannel('buzz/native_emoji_picker');
        var presented = false;
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(channel, (call) async {
              if (call.method == 'present') {
                presented = true;
                return true;
              }
              return null;
            });
        try {
          final controller = await pumpComposer(tester);
          await tester.enterText(find.byType(TextField), 'hello');
          await tester.pumpAndSettle();
          await tester.tap(find.byTooltip('Emoji'));
          await tester.pumpAndSettle();
          expect(presented, isTrue);
          for (final key in [
            LogicalKeyboardKey.enter,
            LogicalKeyboardKey.tab,
          ]) {
            await tester.sendKeyEvent(key);
            await tester.pump();
            expect(controller.text, 'hello');
            expect(sent, isEmpty);
          }
          await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
            channel.name,
            channel.codec.encodeMethodCall(const MethodCall('dismissed')),
            (_) {},
          );
          await tester.pump();
          await tester.sendKeyEvent(LogicalKeyboardKey.enter);
          await tester.pump();
          expect(sent, ['hello']);
        } finally {
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
              .setMockMethodCallHandler(channel, null);
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      });

      testWidgets('rapid Enter sends once while member scanning is pending', (
        tester,
      ) async {
        final members = Completer<List<ChannelMember>>();
        final controller = await pumpComposer(
          tester,
          membersFuture: members.future,
        );
        await tester.enterText(find.byType(TextField), 'hi @a');
        await tester.pump();
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.pump();
        expect(controller.text, 'hi @Alice ');
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pump();
        expect(sent, isEmpty);
        members.complete([
          ChannelMember(
            pubkey: '1' * 64,
            role: 'member',
            joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
            displayName: 'Alice',
          ),
        ]);
        await tester.pumpAndSettle();
        expect(sent, ['hi @Alice']);
      });

      testWidgets('Tab cannot edit a Solo draft frozen by Paste Image', (
        tester,
      ) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        final clipboard = Completer<Uint8List?>();
        var busy = false;
        final focus = FocusNode();
        addTearDown(focus.dispose);
        final members = [
          ChannelMember(
            pubkey: '1' * 64,
            role: 'member',
            joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
            displayName: 'Alice',
          ),
        ];
        try {
          await tester.pumpWidget(
            _buildComposeBar(
              uploadService: MediaUploadService(
                baseUrl: 'https://relay.example',
                nsec: nostr.Keys.generate().nsec,
                pickGalleryVideo: () async => null,
                pickGalleryImage: () async => null,
                readClipboardImage: () => clipboard.future,
              ),
              focusNode: focus,
              draftMembers: members,
              members: members,
              cachedMembers: members,
              channels: [_makeCurrentChannel()],
              searchPeople: (_) async => const [],
              onSendingChanged: (value) => busy = value,
              onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
            ),
          );
          await _expandComposer(tester);
          await tester.enterText(find.byType(TextField), 'hi @a');
          await tester.pumpAndSettle();
          final field = tester.widget<TextField>(find.byType(TextField));
          final controller = field.controller!;
          expect(popover(), findsOneWidget);

          tester
              .state<EditableTextState>(find.byType(EditableText))
              .showToolbar();
          await tester.pumpAndSettle();
          final menu = tester.widget<AdaptiveTextSelectionToolbar>(
            find.byType(AdaptiveTextSelectionToolbar),
          );
          menu.buttonItems!
              .singleWhere((item) => item.label == 'Paste Image')
              .onPressed!();
          await tester.pump();
          expect(busy, isTrue);
          expect(
            tester.widget<TextField>(find.byType(TextField)).readOnly,
            isTrue,
          );
          expect(focus.hasFocus, isTrue);

          await tester.sendKeyEvent(LogicalKeyboardKey.tab);
          await tester.pump();
          expect(controller.text, 'hi @a');

          clipboard.complete(null);
          await tester.pumpAndSettle();
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();
        } finally {
          if (!clipboard.isCompleted) clipboard.complete(null);
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      });

      testWidgets('Tab without an open picker leaves the draft alone', (
        tester,
      ) async {
        final controller = await pumpComposer(tester);
        await tester.enterText(find.byType(TextField), 'hi');
        await tester.pump();

        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.pump();

        expect(controller.text, 'hi');
        expect(sent, isEmpty);
      });

      testWidgets('Shift+Tab does not accept a mention', (tester) async {
        final focus = FocusNode();
        addTearDown(focus.dispose);
        final controller = await pumpComposer(tester, focusNode: focus);
        await tester.enterText(find.byType(TextField), 'hi @a');
        await tester.pump();
        expect(popover(), findsOneWidget);

        await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
        await tester.pumpAndSettle();

        // Shift+Tab traverses focus away from the field, so the chooser
        // follows it; the query stays live and the chooser returns with it.
        expect(controller.text, 'hi @a');
        expect(focus.hasFocus, isFalse);
        expect(popover(), findsNothing);
        await tester.tap(find.text('hi @a'));
        await tester.pumpAndSettle();
        expect(focus.hasFocus, isTrue);
        expect(controller.text, 'hi @a');
        expect(popover(), findsOneWidget);
        await tester.pump(mentionSearchDebounce * 2);
      });

      testWidgets('Enter sends the message', (tester) async {
        final controller = await pumpComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello');
        await tester.pump();

        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();

        expect(sent, ['hello']);
        expect(controller.text, isEmpty);
      });

      testWidgets('Shift+Enter does not send', (tester) async {
        await pumpComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello');
        await tester.pump();

        await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
        await tester.pumpAndSettle();

        expect(sent, isEmpty);
      });

      testWidgets('the software return key does not send', (tester) async {
        await pumpComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello');
        await tester.pump();

        await tester.testTextInput.receiveAction(TextInputAction.newline);
        await tester.pumpAndSettle();
        expect(sent, isEmpty);

        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        try {
          await sendAndroidImeEnter(tester);
          await tester.pumpAndSettle();
          expect(sent, isEmpty);
          expect(
            tester.widget<TextField>(find.byType(TextField)).controller!.text,
            'hello',
          );

          await tester.sendKeyEvent(
            LogicalKeyboardKey.enter,
            platform: 'android',
            physicalKey: PhysicalKeyboardKey.enter,
          );
          await tester.pumpAndSettle();
          expect(sent, ['hello']);
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      });
    });

    testWidgets('dismisses mention suggestions in the selection frame', (
      tester,
    ) async {
      final signer = nostr.Keys.generate();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(signer.nsec),
          currentPubkey: signer.public,
          relayAgents: [_testAgent('f' * 64)],
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), '@');
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('mention-suggestions-popover')),
        findsOneWidget,
      );

      await tester.tap(find.text('Helper Bot'));
      await tester.pump();

      expect(
        find.byKey(const ValueKey('mention-suggestions-popover')),
        findsNothing,
      );
      expect(find.byType(AnimatedSize), findsOneWidget);
      expect(
        find.byKey(const ValueKey('composer-text-height-motion')),
        findsOneWidget,
      );
      final controller = tester
          .widget<TextField>(find.byType(TextField))
          .controller!;
      expect(controller.text, '@Helper Bot ');
      expect(controller.selection, const TextSelection.collapsed(offset: 12));

      // Rendering the selected agent chip notifies the editor again. That
      // display-only update must not restart the completed mention query.
      await tester.pump(const Duration(milliseconds: 300));
      expect(
        find.byKey(const ValueKey('mention-suggestions-popover')),
        findsNothing,
      );
    });

    testWidgets('reuses rich text layout for selection-only movement', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'abc def ghi');
      await tester.pump();

      final textField = tester.widget<TextField>(find.byType(TextField));
      final controller = textField.controller!;
      final editableContext = tester.element(find.byType(EditableText));
      final before = controller.buildTextSpan(
        context: editableContext,
        style: textField.style,
        withComposing: true,
      );

      controller.selection = const TextSelection(
        baseOffset: 4,
        extentOffset: 7,
      );
      final after = controller.buildTextSpan(
        context: editableContext,
        style: textField.style,
        withComposing: true,
      );

      expect(after, same(before));
    });

    testWidgets('native All Photos picker failures show an error', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      _setMockNativeAttachmentPopoverHandler((call) async {
        return switch (call.method) {
          'isSupported' || 'present' => true,
          'dismiss' => null,
          _ => null,
        };
      });
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async =>
            throw PlatformException(code: 'photo_picker_failed'),
        pickGalleryVideo: () async => null,
      );

      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();
        await _sendNativeAttachmentPopoverCall(tester, 'pickAllPhotos');
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpAndSettle();

        expect(find.text('Couldn’t open photo library'), findsOneWidget);
      } finally {
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('opening the native attachment popover keeps composer focus', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      var presentCalls = 0;
      _setMockNativeAttachmentPopoverHandler((call) async {
        switch (call.method) {
          case 'isSupported':
            return true;
          case 'present':
            presentCalls += 1;
            return true;
          case 'dismiss':
            return null;
        }
        return null;
      });

      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'Hello');
        await tester.pumpAndSettle();

        final textField = tester.widget<TextField>(find.byType(TextField));
        expect(textField.focusNode?.hasFocus, isTrue);

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();

        expect(presentCalls, 1);
        expect(textField.focusNode?.hasFocus, isTrue);
      } finally {
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets(
      'native Voice note waits for the keyboard while the popover dismisses',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        final recorder = _FakeVoiceNoteRecorder();
        _setMockNativeAttachmentPopoverHandler((call) async {
          return switch (call.method) {
            'isSupported' || 'present' => true,
            'dismiss' => null,
            _ => null,
          };
        });

        try {
          await tester.pumpWidget(
            _buildComposeBar(
              uploadService: _testUploadService(nostr.Keys.generate().nsec),
              voiceNoteRecorderFactory: () => recorder,
              onSend:
                  (
                    content,
                    mentionPubkeys, {
                    mediaTags = const <List<String>>[],
                  }) async {},
            ),
          );

          await _expandComposer(tester);
          await _tapComposerControl(tester, 'Attachments', index: 0);
          await tester.pumpAndSettle();
          await _sendNativeAttachmentPopoverCall(tester, 'recordVoiceNote');
          await tester.pump();

          expect(
            find.byKey(const ValueKey('voice-note-recorder')),
            findsNothing,
          );
          expect(recorder.started, isFalse);
          final initialPosition = tester.widget<Transform>(
            find.byKey(const ValueKey('composer-position-transition')),
          );
          expect(initialPosition.transform.getTranslation().y, 0);

          await tester.pump(const Duration(milliseconds: 100));

          final closingKeyboardPosition = tester.widget<Transform>(
            find.byKey(const ValueKey('composer-position-transition')),
          );
          expect(
            closingKeyboardPosition.transform.getTranslation().y,
            greaterThan(0),
          );
          expect(
            closingKeyboardPosition.transform.getTranslation().y,
            lessThan(Grid.twelve + Grid.quarter),
          );
          expect(recorder.started, isFalse);

          tester.view.viewInsets = FakeViewPadding.zero;
          await tester.pumpAndSettle();

          expect(
            find.byKey(const ValueKey('voice-note-recorder')),
            findsOneWidget,
          );
          expect(recorder.started, isTrue);
        } finally {
          await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
          await tester.pumpWidget(const SizedBox.shrink());
          tester.view.reset();
          _setMockNativeAttachmentPopoverHandler(null);
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    testWidgets('leaving a focused composer dismisses the native keyboard', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      var dismissCalls = 0;
      _setMockNativeAttachmentPopoverHandler((call) async {
        switch (call.method) {
          case 'isSupported':
          case 'present':
            return true;
          case 'dismiss':
            dismissCalls += 1;
            return null;
        }
        return null;
      });

      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        final focusNode = tester
            .widget<TextField>(find.byType(TextField))
            .focusNode!;
        expect(focusNode.hasFocus, isTrue);

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();
        expect(focusNode.hasFocus, isTrue);

        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pumpAndSettle();

        expect(focusNode.hasFocus, isFalse);
        expect(dismissCalls, 1);
      } finally {
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets(
      'unsupported iOS attachment popover unfocuses before fallback menu',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        _setMockNativeAttachmentPopoverHandler((call) async {
          return switch (call.method) {
            'isSupported' => false,
            'dismiss' => null,
            _ => null,
          };
        });

        try {
          await tester.pumpWidget(
            _buildComposeBar(
              uploadService: _testUploadService(nostr.Keys.generate().nsec),
              onSend:
                  (
                    content,
                    mentionPubkeys, {
                    mediaTags = const <List<String>>[],
                  }) async {},
            ),
          );

          await _expandComposer(tester);
          await tester.enterText(find.byType(TextField), 'Hello');
          await tester.pumpAndSettle();

          final textField = tester.widget<TextField>(find.byType(TextField));
          expect(textField.focusNode?.hasFocus, isTrue);

          await _tapComposerControl(tester, 'Attachments', index: 0);
          await tester.pumpAndSettle();

          expect(textField.focusNode?.hasFocus, isFalse);
          expect(find.byKey(const ValueKey('attachment-menu')), findsOneWidget);
        } finally {
          await tester.pumpWidget(const SizedBox.shrink());
          _setMockNativeAttachmentPopoverHandler(null);
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    testWidgets('disposing a non-owner keeps native popover callbacks active', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      var presentCalls = 0;
      var dismissCalls = 0;
      var pickAllPhotosCalls = 0;
      _setMockNativeAttachmentPopoverHandler((call) async {
        switch (call.method) {
          case 'isSupported':
            return true;
          case 'present':
            presentCalls += 1;
            return true;
          case 'dismiss':
            dismissCalls += 1;
            return null;
        }
        return null;
      });
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async {
          pickAllPhotosCalls += 1;
          return const [];
        },
        pickGalleryVideo: () async => null,
      );

      try {
        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: true,
          ),
        );

        await _tapComposerControl(tester, 'Attachments', index: 1);
        await tester.pumpAndSettle();
        expect(presentCalls, 1);

        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: false,
          ),
        );
        await tester.pumpAndSettle();
        expect(dismissCalls, 0);

        await _sendNativeAttachmentPopoverCall(tester, 'pickAllPhotos');
        await tester.pumpAndSettle();
        expect(pickAllPhotosCalls, 1);

        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
      } finally {
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets(
      'a pending native popover does not claim another composer tap',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        final supportResult = Completer<bool>();
        var supportCalls = 0;
        var presentCalls = 0;
        _setMockNativeAttachmentPopoverHandler((call) async {
          switch (call.method) {
            case 'isSupported':
              supportCalls += 1;
              return supportResult.future;
            case 'present':
              presentCalls += 1;
              return true;
            case 'dismiss':
              return null;
          }
          return null;
        });
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
          pickGalleryImage: () async => null,
          pickGalleryImages: () async => const [],
          pickGalleryVideo: () async => null,
        );

        try {
          await tester.pumpWidget(
            _buildNativePopoverOwnershipHarness(
              uploadService: uploadService,
              includeFirstComposer: true,
            ),
          );

          await _tapComposerControl(tester, 'Attachments', index: 0);
          await tester.pump();
          await _tapComposerControl(tester, 'Attachments', index: 1);
          await tester.pumpAndSettle();

          expect(supportCalls, 1);
          expect(presentCalls, 0);
          expect(
            find.descendant(
              of: find.byKey(const ValueKey('first-composer')),
              matching: find.byTooltip('Close attachments'),
            ),
            findsNothing,
          );
          expect(
            find.descendant(
              of: find.byKey(const ValueKey('second-composer')),
              matching: find.byTooltip('Close attachments'),
            ),
            findsWidgets,
          );

          supportResult.complete(true);
          await tester.pumpAndSettle();
          expect(presentCalls, 0);
          expect(
            find.descendant(
              of: find.byKey(const ValueKey('first-composer')),
              matching: find.byTooltip('Close attachments'),
            ),
            findsNothing,
          );
        } finally {
          if (!supportResult.isCompleted) supportResult.complete(false);
          await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
          await tester.pumpWidget(const SizedBox.shrink());
          _setMockNativeAttachmentPopoverHandler(null);
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    testWidgets('a repeated owner tap keeps its pending native presentation', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      final supportResult = Completer<bool>();
      var supportCalls = 0;
      var presentCalls = 0;
      _setMockNativeAttachmentPopoverHandler((call) async {
        switch (call.method) {
          case 'isSupported':
            supportCalls += 1;
            return supportResult.future;
          case 'present':
            presentCalls += 1;
            return true;
          case 'dismiss':
            return null;
        }
        return null;
      });
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async => const [],
        pickGalleryVideo: () async => null,
      );

      try {
        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: false,
          ),
        );

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pump();
        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();

        expect(supportCalls, 1);
        expect(presentCalls, 0);

        supportResult.complete(true);
        await tester.pumpAndSettle();

        expect(presentCalls, 1);
        expect(find.byTooltip('Close attachments'), findsNothing);
      } finally {
        if (!supportResult.isCompleted) supportResult.complete(false);
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('disposing the native popover owner releases ownership', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      var presentCalls = 0;
      var dismissCalls = 0;
      _setMockNativeAttachmentPopoverHandler((call) async {
        switch (call.method) {
          case 'isSupported':
            return true;
          case 'present':
            presentCalls += 1;
            return true;
          case 'dismiss':
            dismissCalls += 1;
            return null;
        }
        return null;
      });
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async => const [],
        pickGalleryVideo: () async => null,
      );

      try {
        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: true,
          ),
        );

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();
        expect(presentCalls, 1);

        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: false,
          ),
        );
        await tester.pumpAndSettle();
        expect(dismissCalls, 1);

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();
        expect(presentCalls, 2);
      } finally {
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('missing native dismiss bridge still releases ownership', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      var presentCalls = 0;
      _setMockNativeAttachmentPopoverHandler((call) async {
        switch (call.method) {
          case 'isSupported':
            return true;
          case 'present':
            presentCalls += 1;
            return true;
          case 'dismiss':
            throw MissingPluginException('dismiss is unavailable');
        }
        return null;
      });
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async => const [],
        pickGalleryVideo: () async => null,
      );

      try {
        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: true,
          ),
        );

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();
        expect(presentCalls, 1);

        await tester.pumpWidget(
          _buildNativePopoverOwnershipHarness(
            uploadService: uploadService,
            includeFirstComposer: false,
          ),
        );
        await tester.pumpAndSettle();

        await _tapComposerControl(tester, 'Attachments', index: 0);
        await tester.pumpAndSettle();
        expect(presentCalls, 2);
      } finally {
        await _sendNativeAttachmentPopoverCall(tester, 'dismissed');
        await tester.pumpWidget(const SizedBox.shrink());
        _setMockNativeAttachmentPopoverHandler(null);
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('uploads an image and sends markdown plus imeta tags', (
      tester,
    ) async {
      final keychain = nostr.Keys.generate();
      final nsec = keychain.nsec;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nsec,
        httpClient: http_testing.MockClient((request) async {
          return http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/test.png',
              'sha256':
                  '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
              'size': 16,
              'type': 'image/png',
              'uploaded': 1,
              'thumb': 'https://relay.example/media/test.thumb.jpg',
            }),
            200,
          );
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async =>
            XFile.fromData(_pngBytes, name: 'tiny.png'),
      );

      String? sentContent;
      List<List<String>> sentMediaTags = const [];
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sentContent = content;
                sentMediaTags = mediaTags;
              },
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Remove attachment'), findsOneWidget);

      await _expandComposer(tester);
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _pumpUntilUpload(tester, () => sentContent != null);
      await tester.pumpAndSettle();

      expect(sentContent, '\n![image](https://relay.example/media/test.png)');
      expect(sentMediaTags, hasLength(1));
      expect(sentMediaTags.first.first, 'imeta');
      expect(
        sentMediaTags.first,
        contains('url https://relay.example/media/test.png'),
      );
      expect(find.byTooltip('Remove attachment'), findsNothing);
    });

    testWidgets('uploads multiple system-selected photos in picker order', (
      tester,
    ) async {
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        httpClient: http_testing.MockClient((request) async {
          final mimeType = request.headers.entries
              .firstWhere((entry) => entry.key.toLowerCase() == 'content-type')
              .value;
          final isGif = mimeType == 'image/gif';
          return http.Response(
            jsonEncode({
              'url': isGif
                  ? 'https://relay.example/media/two.gif'
                  : 'https://relay.example/media/one.png',
              'sha256': isGif
                  ? '2222222222222222222222222222222222222222222222222222222222222222'
                  : '1111111111111111111111111111111111111111111111111111111111111111',
              'size': request.bodyBytes.length,
              'type': mimeType,
              'uploaded': 1,
            }),
            200,
          );
        }),
        pickGalleryImage: () async => null,
        pickGalleryImages: () async => [
          XFile.fromData(_pngBytes, name: 'one.png'),
          XFile.fromData(_gifBytes, name: 'two.gif'),
        ],
        pickGalleryVideo: () async => null,
      );

      String? sentContent;
      List<List<String>> sentMediaTags = const [];
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sentContent = content;
                sentMediaTags = mediaTags;
              },
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Remove attachment'), findsNWidgets(2));

      await _expandComposer(tester);
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _pumpUntilUpload(tester, () => sentContent != null);
      await tester.pumpAndSettle();

      expect(
        sentContent,
        '\n![image](https://relay.example/media/one.png)'
        '\n![image](https://relay.example/media/two.gif)',
      );
      expect(sentMediaTags, hasLength(2));
      expect(sentMediaTags.map((tag) => tag[1]), [
        'url https://relay.example/media/one.png',
        'url https://relay.example/media/two.gif',
      ]);
    });

    testWidgets('defers system-selected photo uploads until send', (
      tester,
    ) async {
      final releaseFirstBatch = Completer<void>();
      var requestsStarted = 0;
      var activeRequests = 0;
      var peakActiveRequests = 0;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        httpClient: http_testing.MockClient((request) async {
          requestsStarted += 1;
          final requestNumber = requestsStarted;
          activeRequests += 1;
          peakActiveRequests = math.max(peakActiveRequests, activeRequests);
          if (requestNumber <= 3) {
            await releaseFirstBatch.future;
          }
          activeRequests -= 1;
          return http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/photo-$requestNumber.png',
              'sha256':
                  '1111111111111111111111111111111111111111111111111111111111111111',
              'size': request.bodyBytes.length,
              'type': 'image/png',
              'uploaded': 1,
            }),
            200,
          );
        }),
        pickGalleryImage: () async => null,
        pickGalleryImages: () async => [
          for (var index = 0; index < 5; index += 1)
            XFile.fromData(_pngBytes, name: 'photo-$index.png'),
        ],
        pickGalleryVideo: () async => null,
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      expect(requestsStarted, 0);
      expect(peakActiveRequests, 0);
    });

    testWidgets('numbers recent photo selection and returns to the menu', (
      tester,
    ) async {
      final photoLibrary = _FakePhotoLibrary([
        RecentPhoto(id: 'one', thumbnailBytes: _gifBytes),
        RecentPhoto(id: 'two', thumbnailBytes: _gifBytes),
        RecentPhoto(id: 'three', thumbnailBytes: _gifBytes),
      ]);

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          photoLibrary: photoLibrary,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      final compactComposerWidth = tester
          .getSize(find.byKey(const ValueKey('composer-width-transition')))
          .width;

      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Photos'));
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('photo-gallery-picker')),
        findsOneWidget,
      );
      expect(find.byTooltip('Back to attachment options'), findsWidgets);
      expect(find.text('All photos'), findsOneWidget);
      expect(
        tester
            .getSize(find.byKey(const ValueKey('attachment-surface-popover')))
            .width,
        closeTo(compactComposerWidth + 4 * Grid.twelve, 0.5),
      );

      await tester.tap(find.byKey(const ValueKey('recent-photo-two')));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('recent-photo-one')));
      await tester.pumpAndSettle();

      final navigator = Navigator.of(tester.element(find.byType(ComposeBar)));
      unawaited(
        navigator.push<void>(
          MaterialPageRoute(
            builder: (_) => const Scaffold(body: Text('Another conversation')),
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('Add 2 photos'), findsNothing);
      navigator.pop();
      await tester.pumpAndSettle();

      expect(find.text('Add 2 photos'), findsOneWidget);
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('photo-selection-index-two')),
          matching: find.text('1'),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('photo-selection-index-one')),
          matching: find.text('2'),
        ),
        findsOneWidget,
      );

      await tester.binding.setSurfaceSize(const Size(700, 215));
      addTearDown(() => tester.binding.setSurfaceSize(null));
      await tester.pumpAndSettle();
      final addPhotos = find.text('Add 2 photos');
      await tester.ensureVisible(addPhotos);
      await tester.pumpAndSettle();
      expect(addPhotos.hitTestable(), findsOneWidget);
      await tester.binding.setSurfaceSize(null);
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('recent-photo-two')));
      await tester.pumpAndSettle();

      expect(find.text('Add 1 photo'), findsOneWidget);
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('photo-selection-index-one')),
          matching: find.text('1'),
        ),
        findsOneWidget,
      );

      await tester.tap(find.byKey(const ValueKey('photo-gallery-back')));
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('photo-gallery-picker')), findsNothing);
      expect(find.byTooltip('Close attachments').hitTestable(), findsOneWidget);
      expect(find.text('Camera'), findsOneWidget);
      expect(find.text('Photos'), findsOneWidget);
    });

    testWidgets('attachment menu uses roomy rows and surrounding padding', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openAttachmentMenu(tester);

      final menu = find.byKey(const ValueKey('attachment-menu'));
      final surface = find.byKey(const ValueKey('attachment-surface-popover'));
      final rows = [
        for (final label in ['camera', 'photos', 'voice note', 'files'])
          find.byKey(ValueKey('attachment-menu-item-$label')),
      ];
      expect(find.text('Video'), findsNothing);
      final menuRect = tester.getRect(menu);

      final material = tester.widget<Material>(surface);
      expect(material.borderRadius, BorderRadius.circular(24));
      expect(material.elevation, 4);
      expect(menuRect.size, const Size(280, 264));
      for (final row in rows) {
        expect(tester.getSize(row).height, 52);
        expect(tester.getRect(row).left - menuRect.left, Grid.xs);
        expect(menuRect.right - tester.getRect(row).right, Grid.xs);
      }
      for (final label in ['Camera', 'Photos', 'Voice note', 'Files']) {
        final text = tester.widget<Text>(find.text(label));
        expect(text.style?.fontSize, 20);
        expect(text.style?.fontFamily, 'Inter');
      }
      final icons = [
        for (final label in ['camera', 'photos', 'voice note', 'files'])
          find.byKey(ValueKey('attachment-menu-icon-$label')),
      ];
      final labels = [
        for (final label in ['camera', 'photos', 'voice note', 'files'])
          find.byKey(ValueKey('attachment-menu-label-$label')),
      ];
      for (final icon in icons) {
        expect(tester.getSize(icon).width, 28);
        expect(
          tester
              .widget<Icon>(
                find.descendant(of: icon, matching: find.byType(Icon)),
              )
              .size,
          24,
        );
      }
      final labelLeft = tester.getRect(labels.first).left;
      for (var index = 0; index < labels.length; index += 1) {
        expect(tester.getRect(labels[index]).left, labelLeft);
        expect(
          tester.getRect(labels[index]).center.dy,
          tester.getRect(rows[index]).center.dy,
        );
      }
      expect(tester.getRect(rows.first).top - menuRect.top, Grid.xs);
      expect(menuRect.bottom - tester.getRect(rows.last).bottom, Grid.xs);
      for (var index = 1; index < rows.length; index += 1) {
        expect(
          tester.getRect(rows[index]).top -
              tester.getRect(rows[index - 1]).bottom,
          Grid.xxs,
        );
      }
    });

    testWidgets('tapping outside dismisses the Android attachment menu', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        tester.view.viewInsets = const FakeViewPadding(bottom: 240);
        addTearDown(tester.view.reset);
        await tester.pumpAndSettle();
        await _openAttachmentMenu(tester);
        expect(find.byKey(const ValueKey('attachment-menu')), findsOneWidget);
        tester.view.viewInsets = FakeViewPadding.zero;
        await tester.pumpAndSettle();
        await tester.tapAt(const Offset(24, 24));
        await tester.pumpAndSettle();

        expect(find.byKey(const ValueKey('attachment-menu')), findsNothing);
        expect(
          find.byKey(const ValueKey('attachment-dismiss-barrier')),
          findsNothing,
        );
        expect(find.byType(TextField), findsNothing);
        expect(find.byTooltip('Add attachment').hitTestable(), findsOneWidget);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets(
      'attachment menu grows rows and scrolls for accessibility text',
      (tester) async {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            textScaler: const TextScaler.linear(4),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _openAttachmentMenu(tester);

        final menu = find.byKey(const ValueKey('attachment-menu'));
        final rows = [
          for (final label in ['camera', 'photos', 'voice note', 'files'])
            find.byKey(ValueKey('attachment-menu-item-$label')),
        ];
        expect(tester.getSize(menu), const Size(280, 372));
        expect(tester.getSize(rows.first).height, greaterThan(52));
        await tester.drag(
          find.byKey(const ValueKey('attachment-menu-scroll')),
          const Offset(0, -300),
        );
        await tester.pump();
        expect(tester.getSize(rows.last).height, greaterThan(52));
        expect(tester.takeException(), isNull);
      },
    );

    testWidgets('defers camera startup until the surface morph finishes', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(nostr.Keys.generate().nsec),
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        final compactComposerWidth = tester
            .getSize(find.byKey(const ValueKey('composer-width-transition')))
            .width;

        await _openAttachmentMenu(tester);
        await tester.tap(find.text('Camera'));
        await tester.pump();

        expect(
          find.byKey(const ValueKey('camera-initialization-deferred')),
          findsOneWidget,
        );

        await tester.pump(const Duration(milliseconds: 300));
        expect(
          find.byKey(const ValueKey('camera-initialization-deferred')),
          findsOneWidget,
        );

        await tester.pump(const Duration(milliseconds: 20));
        expect(
          find.byKey(const ValueKey('camera-initialization-ready')),
          findsOneWidget,
        );
        expect(
          tester
              .getSize(find.byKey(const ValueKey('attachment-surface-popover')))
              .width,
          closeTo(compactComposerWidth + 4 * Grid.twelve, 0.5),
        );
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('photo picker errors keep the action visible at large text', (
      tester,
    ) async {
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async =>
            throw PlatformException(code: 'photo_picker_failed'),
        pickGalleryVideo: () async => null,
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          textScaler: const TextScaler.linear(1.2),
          photoLibrary: _FakePhotoLibrary([
            RecentPhoto(id: 'one', thumbnailBytes: _gifBytes),
            RecentPhoto(id: 'two', thumbnailBytes: _gifBytes),
            RecentPhoto(id: 'three', thumbnailBytes: _gifBytes),
            RecentPhoto(id: 'four', thumbnailBytes: _gifBytes),
          ]),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      expect(tester.takeException(), isNull);
      expect(find.byKey(const ValueKey('photo-gallery-error')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('photo-gallery-action')).hitTestable(),
        findsOneWidget,
      );
    });

    testWidgets('ComposeBar retains submitted origin through delayed upload', (
      tester,
    ) async {
      final uploadResponse = Completer<http.Response>();
      var requestReceived = false;
      Rect? submittedOrigin;
      var sent = false;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        httpClient: http_testing.MockClient((_) {
          requestReceived = true;
          return uploadResponse.future;
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async => null,
        pickGalleryImages: () async => [
          XFile.fromData(_pngBytes, name: 'tiny.png'),
        ],
      );
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sent = true;
                submittedOrigin = ComposerSendOrigin.current;
              },
        ),
      );
      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();
      await _expandComposer(tester);
      final composer = tester.getRect(
        find.byKey(const ValueKey('composer-surface')),
      );
      await tester.tap(
        find
            .ancestor(
              of: find.byIcon(BuzzIcons.arrowUp),
              matching: find.byType(IconButton),
            )
            .hitTestable(),
      );
      await tester.pump(const Duration(seconds: 5));
      await _pumpUntilUpload(tester, () => requestReceived);
      expect(sent, isFalse);
      // Layout changes during upload must not replace the submitted geometry.
      tester.view.physicalSize = Size(
        tester.view.physicalSize.width,
        tester.view.physicalSize.height + 200,
      );
      addTearDown(tester.view.resetPhysicalSize);
      await tester.pump();
      uploadResponse.complete(
        http.Response(
          jsonEncode({
            'url': 'https://relay.example/media/test.png',
            'sha256':
                '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
            'size': 16,
            'type': 'image/png',
            'uploaded': 1,
          }),
          200,
        ),
      );
      await tester.pumpAndSettle();
      expect(sent, isTrue);
      expect(submittedOrigin, isNotNull);
      expect(submittedOrigin, composer);
      expect(ComposerSendOrigin.current, isNull);
    });

    testWidgets(
      'shows post-send upload progress above the composer and cancels',
      (tester) async {
        final uploadResponse = Completer<http.Response>();
        var sent = false;
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
          httpClient: http_testing.MockClient(
            (request) => uploadResponse.future,
          ),
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async => null,
          pickGalleryImages: () async => [
            XFile.fromData(_pngBytes, name: 'tiny.png'),
          ],
        );

        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {
                  sent = true;
                },
          ),
        );

        await _openSystemPhotoPicker(tester);
        await tester.pump();

        expect(
          find.byKey(const ValueKey('compose-upload-progress')),
          findsNothing,
        );

        await _expandComposer(tester);
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await _pumpUntilUpload(
          tester,
          () => find.text('100%').evaluate().isNotEmpty,
        );

        expect(
          find.byKey(const ValueKey('compose-upload-progress')),
          findsOneWidget,
        );
        expect(find.text('Uploading'), findsOneWidget);
        expect(find.text('100%'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('compose-upload-cancel')),
          findsOneWidget,
        );
        expect(
          tester
              .widget<AnimatedFractionallySizedBox>(
                find.byKey(const ValueKey('compose-upload-progress-fill')),
              )
              .widthFactor,
          1,
        );
        final progressFill = tester.widget<ColoredBox>(
          find.descendant(
            of: find.byKey(const ValueKey('compose-upload-progress-fill')),
            matching: find.byType(ColoredBox),
          ),
        );
        expect(progressFill.color.a, closeTo(0.12, 0.001));
        expect(
          tester
              .widget<AnimatedFractionallySizedBox>(
                find.byKey(const ValueKey('compose-upload-progress-fill')),
              )
              .heightFactor,
          1,
        );
        expect(
          tester
              .widget<Padding>(
                find.byKey(const ValueKey('compose-upload-cancel-padding')),
              )
              .padding,
          const EdgeInsets.symmetric(
            horizontal: Grid.half,
            vertical: Grid.quarter,
          ),
        );

        await tester.pump(const Duration(milliseconds: 220));
        await tester.tap(find.byKey(const ValueKey('compose-upload-cancel')));
        await tester.pump();
        expect(
          find.byKey(const ValueKey('compose-upload-progress')),
          findsOneWidget,
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('compose-upload-progress')),
          findsNothing,
        );

        uploadResponse.complete(
          http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/test.png',
              'sha256':
                  '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
              'size': 16,
              'type': 'image/png',
              'uploaded': 1,
            }),
            200,
          ),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('compose-upload-progress')),
          findsNothing,
        );
        expect(sent, isFalse);
      },
    );

    testWidgets('surfaces an error and keeps the draft when a community switch '
        'cancels a text-only send', (tester) async {
      final agentPubkey = 'c' * 64;
      final signer = nostr.Keys.generate();
      final publishedEvents = <Map<String, dynamic>>[];
      var sendCount = 0;

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(signer.nsec),
          currentPubkey: signer.public,
          relayAgents: [_testAgent(agentPubkey)],
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          relayConfig: () => _SwitchableRelayConfigNotifier(
            RelayConfig(baseUrl: 'https://relay.example', nsec: signer.nsec),
          ),
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {
            sendCount += 1;
          },
        ),
      );

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      final session = container.read(relaySessionProvider.notifier);
      // Switch community the moment the agent's kind:9000 add is
      // acknowledged. That is the only window in which the guard can fire:
      // everything before the first relay round trip runs in the same
      // microtask as the ChannelActions read.
      session.debugAttachSocketForTest(
        _RecordingRelaySocket(
          publishedEvents,
          session.debugHandleSocketMessageForTest,
          onEventAcknowledged: (event) {
            if (event['kind'] != 9000) return;
            container
                .read(relayConfigProvider.notifier)
                .update(baseUrl: 'https://other.example', nsec: signer.nsec);
          },
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'hello @hel');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Helper Bot'));
      await tester.pumpAndSettle();
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _inviteOutside(tester);
      await tester.pumpAndSettle();

      // The cancelled send must not reach the relay.
      expect(sendCount, 0);
      // The escaped StateError itself is pinned by flutter_test's own
      // unhandled-exception reporting, which fails this test if the error
      // is not caught. Deliberately no `takeException()` row: the framework
      // has already consumed the error by this point, so such a row reads
      // null whether or not the error escaped, and would never fail.
      //
      // What needs pinning is the user-visible half. The composer's own
      // error line cannot carry it, because the same identity change resets
      // that state on the very next frame, so the surface must outlive the
      // switch.
      expect(
        find.widgetWithText(SnackBar, 'Not sent. Community changed.'),
        findsOneWidget,
      );
      // Characterization, not a fix: the unsent text is already retained in
      // the originating community's own draft store (the send path never
      // reaches `clearComposer`, and the persist listener wrote it while
      // typing), so it is waiting when the user switches back. This row
      // holds without the catch above and exists to keep it that way.
      final storedDrafts = _testPrefs.getString(
        'compose_drafts_v1:https://relay.example:${signer.public}',
      );
      expect(storedDrafts, isNotNull);
      expect(
        (jsonDecode(storedDrafts!) as List)
            .map((d) => (d as Map<String, dynamic>)['text'])
            .toList(),
        contains('hello @Helper Bot '),
      );
    });

    testWidgets(
      'stale channel actions cannot invite after a community switch',
      (tester) async {
        final signer = nostr.Keys.generate();
        final publishedEvents = <Map<String, dynamic>>[];
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            relayConfig: () => _SwitchableRelayConfigNotifier(
              RelayConfig(baseUrl: 'https://relay.example', nsec: signer.nsec),
            ),
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
          ),
        );

        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        final session = container.read(relaySessionProvider.notifier);
        session.debugAttachSocketForTest(
          _RecordingRelaySocket(
            publishedEvents,
            session.debugHandleSocketMessageForTest,
          ),
        );
        final staleActions = container.read(channelActionsProvider);

        container
            .read(relayConfigProvider.notifier)
            .update(baseUrl: 'https://other-community.example', nsec: null);
        await tester.pump();

        await expectLater(
          staleActions.addMembers(
            channelId: 'channel-1',
            pubkeys: ['c' * 64],
            role: 'bot',
          ),
          throwsA(isA<StateError>()),
        );
        expect(publishedEvents, isEmpty);
      },
    );

    testWidgets(
      'does not add a mentioned non-member when media upload is cancelled',
      (tester) async {
        final agentPubkey = 'c' * 64;
        final signer = nostr.Keys.generate();
        final publishedEvents = <Map<String, dynamic>>[];
        final uploadResponse = Completer<http.Response>();
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: signer.nsec,
          httpClient: http_testing.MockClient(
            (request) => uploadResponse.future,
          ),
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async => null,
          pickGalleryImages: () async => [
            XFile.fromData(_pngBytes, name: 'tiny.png'),
          ],
        );

        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            currentPubkey: signer.public,
            relayAgents: [_testAgent(agentPubkey)],
            channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
          ),
        );

        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        final session = container.read(relaySessionProvider.notifier);
        final socket = _RecordingRelaySocket(
          publishedEvents,
          session.debugHandleSocketMessageForTest,
        );
        session.debugAttachSocketForTest(socket);

        await _openSystemPhotoPicker(tester);
        await tester.pumpAndSettle();
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await _inviteOutside(tester);
        await tester.pump();

        expect(
          publishedEvents.where((event) => event['kind'] == 9000),
          isEmpty,
        );

        await tester.pump(const Duration(milliseconds: 220));
        await tester.tap(find.byKey(const ValueKey('compose-upload-cancel')));
        uploadResponse.complete(
          http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/test.png',
              'sha256':
                  '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
              'size': 16,
              'type': 'image/png',
              'uploaded': 1,
            }),
            200,
          ),
        );
        await tester.pumpAndSettle();

        expect(
          publishedEvents.where((event) => event['kind'] == 9000),
          isEmpty,
        );
      },
    );

    testWidgets('renders markdown formatting without visible delimiters', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(
        find.byType(TextField),
        '**bold** _italic_ ~~strike~~ `code`',
      );

      final textField = tester.widget<TextField>(find.byType(TextField));
      final textSpan = textField.controller!.buildTextSpan(
        context: tester.element(find.byType(TextField)),
        style: tester.element(find.byType(TextField)).textTheme.bodyLarge,
        withComposing: false,
      );
      final spans = _flattenStyledTextSpans(textSpan);

      expect(textSpan.toPlainText(), '**bold** _italic_ ~~strike~~ `code`');
      expect(
        spans.singleWhere((span) => span.text == 'bold').style.fontWeight,
        FontWeight.w700,
      );
      expect(
        spans.singleWhere((span) => span.text == 'italic').style.fontStyle,
        FontStyle.italic,
      );
      expect(
        spans.singleWhere((span) => span.text == 'strike').style.decoration,
        TextDecoration.lineThrough,
      );
      expect(
        spans.singleWhere((span) => span.text == 'code').style.fontFamily,
        'GeistMono',
      );
      expect(
        spans
            .where((span) => {'**', '_', '~~', '`'}.contains(span.text))
            .every((span) => (span.style.fontSize ?? 1) < 1),
        isTrue,
      );

      textField.controller!.value = textField.controller!.value.copyWith(
        composing: const TextRange(start: 2, end: 6),
      );
      final composingSpan = textField.controller!.buildTextSpan(
        context: tester.element(find.byType(TextField)),
        style: tester.element(find.byType(TextField)).textTheme.bodyLarge,
        withComposing: true,
      );
      final composingSpans = _flattenStyledTextSpans(composingSpan);
      expect(
        composingSpans
            .where((span) => span.text == '**')
            .every((span) => (span.style.fontSize ?? 1) < 1),
        isTrue,
      );
      expect(
        composingSpans
            .singleWhere((span) => span.text == 'bold')
            .style
            .decoration,
        TextDecoration.underline,
      );
    });

    testWidgets('builds channel names once per channel list, not per build', (
      tester,
    ) async {
      final channels = _IterationCountingChannels([
        _makeChannel(name: 'engineering', channelType: 'stream'),
      ]);
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          channels: channels,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _expandComposer(tester);
      await tester.pump();
      expect(channels.iterations, greaterThan(0));
      final settled = channels.iterations;

      // Typing and keyboard frames rebuild the composer without changing the
      // channel list.
      addTearDown(tester.view.resetViewInsets);
      for (var i = 1; i <= 5; i++) {
        tester.view.viewInsets = FakeViewPadding(bottom: i * 40.0);
        await tester.enterText(find.byType(TextField), 'draft $i');
        await tester.pump();
      }

      expect(channels.iterations, settled);
    });

    testWidgets('composer channel chips follow channel list changes', (
      tester,
    ) async {
      const channelId = '580ca78b-9dae-46f3-8854-bd671853ba32';
      Channel named(String name) => Channel(
        id: channelId,
        name: name,
        channelType: 'stream',
        visibility: 'open',
        description: '',
        createdBy: 'creator',
        createdAt: DateTime(2026),
        memberCount: 1,
        isMember: true,
      );
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          channels: [named('engineering')],
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _expandComposer(tester);
      await tester.enterText(
        find.byType(TextField),
        'buzz://channel/$channelId',
      );
      await tester.pump();
      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:engineering')),
        findsOneWidget,
      );

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      (container.read(channelsProvider.notifier) as _FakeChannelsNotifier)
          .replaceChannels([named('platform')]);
      await tester.pump();

      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:platform')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:engineering')),
        findsNothing,
      );
    });

    testWidgets('renders all five permalink types as composer chips', (
      tester,
    ) async {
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
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          channels: [
            Channel(
              id: channelId,
              name: 'engineering',
              channelType: 'stream',
              visibility: 'open',
              description: '',
              createdBy: 'creator',
              createdAt: DateTime(2026),
              memberCount: 1,
              isMember: true,
            ),
          ],
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );

      await _expandComposer(tester);
      final full = '${urls.join(' ')} ';
      await tester.enterText(find.byType(TextField), full);
      await tester.pump();

      Finder linkChips() => find.byWidgetPredicate(
        (widget) =>
            widget.key is ValueKey<String> &&
            (widget.key! as ValueKey<String>).value.startsWith(
              'composer-buzz-link-chip:',
            ),
      );
      expect(linkChips(), findsNWidgets(5));
      expect(
        find.byKey(
          const ValueKey('composer-buzz-link-chip:engineering · cdcdcdcd'),
        ),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:engineering')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:buzz')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:buzz · cdcdcdcd')),
        findsNWidgets(2),
      );
      final controller = tester
          .widget<TextField>(find.byType(TextField))
          .controller!;
      expect(controller.text, full);
      Future<void> setValue(String text, int caret) async {
        controller.value = TextEditingValue(
          text: text,
          selection: TextSelection.collapsed(offset: caret),
        );
        await tester.pump();
      }

      // An IME edit that leaves text composing is never rewritten, so the
      // composition stays intact.
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: full.substring(0, full.length - 1),
          selection: TextSelection.collapsed(offset: full.length - 1),
          composing: TextRange(start: full.length - 2, end: full.length - 1),
        ),
      );
      await tester.pump();
      expect(controller.text, full.substring(0, full.length - 1));
      await setValue(full, full.length);

      // Soft-keyboard backspace removes the space, which reveals the link's
      // URL; the next backspace edits it one character at a time.
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: urls.join(' '),
          selection: TextSelection.collapsed(offset: full.length - 1),
        ),
      );
      await tester.pump();
      expect(controller.text, urls.join(' '));
      expect(linkChips(), findsNWidgets(4));
      await tester.sendKeyEvent(LogicalKeyboardKey.backspace);
      await tester.pump();
      expect(controller.text, full.substring(0, full.length - 2));
      expect(linkChips(), findsNWidgets(4));

      // Moving the caret back past the space reveals the link too, and
      // moving it away turns the link back into a chip.
      await setValue(full, full.length);
      expect(linkChips(), findsNWidgets(5));
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowLeft);
      await tester.pump();
      expect(controller.selection.baseOffset, full.length - 1);
      expect(linkChips(), findsNWidgets(4));
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowRight);
      await tester.pump();
      expect(linkChips(), findsNWidgets(5));

      // Hardware backspace right after a chip, with the caret past the space
      // next to it, still removes only the space.
      final secondEnd = urls[0].length + 1 + urls[1].length;
      await setValue(full, secondEnd + 1);
      await tester.sendKeyEvent(LogicalKeyboardKey.backspace);
      await tester.pump();
      expect(controller.text, full.replaceRange(secondEnd, secondEnd + 1, ''));
      expect(controller.selection.baseOffset, secondEnd);

      // A chip draws as one glyph at its first offset. A tap on its left
      // half lands before it, and one on its right half (just after the
      // glyph) goes after it, wherever the caret was.
      await setValue(full, full.length);
      controller.selection = const TextSelection.collapsed(offset: 1);
      await tester.pump();
      expect(controller.selection.baseOffset, urls[0].length);
      controller.selection = const TextSelection.collapsed(offset: 0);
      await tester.pump();
      controller.selection = const TextSelection.collapsed(offset: 1);
      await tester.pump();
      expect(controller.selection.baseOffset, urls[0].length);
      // A move left into the hidden source, such as a word left, steps over
      // the chip to its start, and an arrow right from its start steps over
      // it to its end.
      await setValue(full, full.length);
      controller.selection = const TextSelection.collapsed(offset: 3);
      await tester.pump();
      expect(controller.selection, const TextSelection.collapsed(offset: 0));
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowRight);
      await tester.pump();
      expect(controller.selection.baseOffset, urls[0].length);
      // A selection that covers part of a chip grows to cover all of it.
      await setValue(full, full.length);
      controller.selection = TextSelection(
        baseOffset: urls[0].length - 3,
        extentOffset: urls[0].length + 4,
      );
      await tester.pump();
      expect(
        controller.selection,
        TextSelection(
          baseOffset: 0,
          extentOffset: urls[0].length + 1 + urls[1].length,
        ),
      );

      // A word delete that runs from past a chip into it removes the whole
      // chip, not just the end of its hidden URL.
      await setValue('a ${urls[1]} b', 3 + urls[1].length);
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: 'a ${urls[1].substring(0, urls[1].length - 4)}b',
          selection: TextSelection.collapsed(offset: urls[1].length - 2),
        ),
      );
      await tester.pump();
      expect(controller.text, 'a b');
      expect(controller.selection.baseOffset, 2);

      // Forward delete before a chip removes it whole, and stays forward
      // when the character before the caret matches the chip's first
      // character (`b|buzz://...`).
      await setValue(full, 0);
      await tester.sendKeyEvent(LogicalKeyboardKey.delete);
      await tester.pump();
      expect(controller.text, full.substring(urls[0].length));
      expect(controller.selection.baseOffset, 0);
      expect(linkChips(), findsNWidgets(4));
      await setValue('b${urls[1]} ', 1);
      await tester.sendKeyEvent(LogicalKeyboardKey.delete);
      await tester.pump();
      expect(controller.text, 'b ');
      expect(controller.selection.baseOffset, 1);

      // Pasting exactly one link adds a space so it is a chip at once.
      await setValue('see ', 4);
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: 'see ${urls[2]}',
          selection: TextSelection.collapsed(offset: 4 + urls[2].length),
        ),
      );
      await tester.pump();
      expect(controller.text, 'see ${urls[2]} ');
      expect(controller.selection.baseOffset, controller.text.length);
      expect(linkChips(), findsOneWidget);
      // A paste that already has a boundary after it, such as punctuation
      // ending a sentence, leaves the surrounding text alone.
      await setValue('See word. ', 4);
      controller.selection = const TextSelection(
        baseOffset: 4,
        extentOffset: 8,
      );
      await tester.pump();
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: 'See ${urls[2]}. ',
          selection: TextSelection.collapsed(offset: 4 + urls[2].length),
        ),
      );
      await tester.pump();
      expect(controller.text, 'See ${urls[2]}. ');
      // A link pasted into code stays exactly as pasted; code never shows
      // chips.
      await setValue('``', 1);
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: '`${urls[2]}`',
          selection: TextSelection.collapsed(offset: 1 + urls[2].length),
        ),
      );
      await tester.pump();
      expect(controller.text, '`${urls[2]}`');
      // So does a link the composer can't show as a chip.
      await setValue('', 0);
      tester.testTextInput.updateEditingValue(
        const TextEditingValue(
          text: 'buzz://repo?x=1',
          selection: TextSelection.collapsed(offset: 15),
        ),
      );
      await tester.pump();
      expect(controller.text, 'buzz://repo?x=1');
      // A selection that leaves a revealed link, which turns it back into a
      // chip, still covers the whole chip.
      final revealedText = 'see ${urls[1]} end';
      await setValue(revealedText, 4 + urls[1].length);
      await setValue(revealedText, 14);
      expect(linkChips(), findsNothing);
      controller.selection = TextSelection(
        baseOffset: 14,
        extentOffset: revealedText.length,
      );
      await tester.pump();
      expect(
        controller.selection,
        TextSelection(baseOffset: 4, extentOffset: revealedText.length),
      );
      expect(linkChips(), findsOneWidget);

      await setValue('see ${urls[2]} ', 5 + urls[2].length);

      // Undo after typing at the end of a revealed link restores it rather
      // than deleting the link.
      await tester.sendKeyEvent(LogicalKeyboardKey.backspace);
      await tester.pump(const Duration(seconds: 1));
      expect(controller.text, 'see ${urls[2]}');
      await tester.enterText(find.byType(TextField), 'see ${urls[2]}x');
      await tester.pump(const Duration(seconds: 1));
      await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
      await tester.sendKeyEvent(LogicalKeyboardKey.keyZ);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
      await tester.pump();
      expect(controller.text, 'see ${urls[2]}');

      // Undo that removes part of a chip along with what follows it restores
      // the shorter text instead of deleting the whole link.
      await tester.enterText(find.byType(TextField), 'buzz://channel/580c');
      await tester.pump(const Duration(seconds: 1));
      await tester.enterText(find.byType(TextField), '${urls[1]} ');
      await tester.pump(const Duration(seconds: 1));
      expect(linkChips(), findsOneWidget);
      await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
      await tester.sendKeyEvent(LogicalKeyboardKey.keyZ);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
      await tester.pump();
      expect(controller.text, 'buzz://channel/580c');

      // Undo that brings back a whole link restores it as it was, without
      // the space a paste would add.
      await tester.enterText(find.byType(TextField), 'see ${urls[1]}');
      await tester.pump(const Duration(seconds: 1));
      await tester.enterText(find.byType(TextField), 'see ');
      await tester.pump(const Duration(seconds: 1));
      await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
      await tester.sendKeyEvent(LogicalKeyboardKey.keyZ);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
      await tester.pump();
      expect(controller.text, 'see ${urls[1]}');
    });

    testWidgets('preserves underscore d-tags and Markdown delimiters', (
      tester,
    ) async {
      final owner = 'ab' * 32;
      final url = 'buzz://repo?owner=$owner&d=my_repo';
      final source = '**$url**';
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), source);
      await tester.pump();

      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:my_repo')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('composer-buzz-link-chip:my')),
        findsNothing,
      );
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        source,
      );

      // A caret after a closing italic or strikethrough delimiter is past the
      // link, so the link stays a chip.
      final plain = 'buzz://repo?owner=$owner&d=buzz';
      for (final wrapped in ['_${plain}_', '~~$plain~~']) {
        await tester.enterText(find.byType(TextField), wrapped);
        await tester.pump();
        expect(
          find.byKey(const ValueKey('composer-buzz-link-chip:buzz')),
          findsOneWidget,
          reason: wrapped,
        );
      }

      // A link pasted over a formatted word already ends at the closing
      // delimiter, so the paste adds no space before the prose after it.
      for (final (open, close) in [('**', '**'), ('_', '_'), ('~~', '~~')]) {
        final before = '${open}word${close}more';
        await tester.enterText(find.byType(TextField), before);
        await tester.pump();
        final controller = tester
            .widget<TextField>(find.byType(TextField))
            .controller!;
        controller.selection = TextSelection(
          baseOffset: open.length,
          extentOffset: open.length + 4,
        );
        await tester.pump();
        final pasted = '$open$plain${close}more';
        tester.testTextInput.updateEditingValue(
          TextEditingValue(
            text: pasted,
            selection: TextSelection.collapsed(
              offset: open.length + plain.length,
            ),
          ),
        );
        await tester.pump();
        expect(controller.text, pasted, reason: before);
        controller.selection = const TextSelection.collapsed(offset: 0);
        await tester.pump();
        expect(
          find.byKey(const ValueKey('composer-buzz-link-chip:buzz')),
          findsOneWidget,
          reason: before,
        );
      }

      // Selection updates can arrive before a frame draws a pasted link as a
      // chip. They still snap to the whole chip.
      await tester.enterText(find.byType(TextField), '');
      await tester.pump();
      tester.testTextInput.updateEditingValue(
        TextEditingValue(
          text: plain,
          selection: TextSelection.collapsed(offset: plain.length),
        ),
      );
      final pastedText = '$plain ';
      for (final extent in [plain.length, plain.length - 1]) {
        tester.testTextInput.updateEditingValue(
          TextEditingValue(
            text: pastedText,
            selection: TextSelection(
              baseOffset: pastedText.length,
              extentOffset: extent,
            ),
          ),
        );
      }
      await tester.pump();
      final pasteController = tester
          .widget<TextField>(find.byType(TextField))
          .controller!;
      expect(pasteController.text, pastedText);
      expect(
        pasteController.selection,
        TextSelection(baseOffset: pastedText.length, extentOffset: 0),
      );
    });

    testWidgets('uses the primary color for formatting actions', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      await tester.tap(find.byIcon(BuzzIcons.aLargeSmall));
      await tester.pumpAndSettle();

      final boldFinder = find.byIcon(BuzzIcons.bold);
      final boldIcon = tester.widget<Icon>(boldFinder);
      final colors = tester.element(boldFinder).colors;
      expect(boldIcon.color, colors.primary);
    }, variant: TargetPlatformVariant.only(TargetPlatform.linux));

    testWidgets('pasted image follows the attachment preview and send path', (
      tester,
    ) async {
      final keychain = nostr.Keys.generate();
      var galleryPickerCalled = false;
      Uint8List? uploadedBytes;
      String? uploadedMimeType;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: keychain.nsec,
        httpClient: http_testing.MockClient((request) async {
          uploadedBytes = request.bodyBytes;
          uploadedMimeType = request.headers['Content-Type'];
          return http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/pasted.png',
              'sha256':
                  '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
              'size': 16,
              'type': 'image/png',
              'uploaded': 1,
              'thumb': 'https://relay.example/media/pasted.thumb.jpg',
            }),
            200,
          );
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async {
          galleryPickerCalled = true;
          return null;
        },
      );

      var busy = false;
      final delivery = Completer<void>();
      String? sentContent;
      List<List<String>> sentMediaTags = const [];
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          draftMembers: const [],
          onSendingChanged: (value) => busy = value,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                expect(busy, isTrue);
                sentContent = content;
                sentMediaTags = mediaTags;
                await delivery.future;
              },
        ),
      );

      await _expandComposer(tester);
      final textField = tester.widget<TextField>(find.byType(TextField));
      final insertionConfiguration = textField.contentInsertionConfiguration;
      expect(insertionConfiguration, isNotNull);
      expect(
        insertionConfiguration!.allowedMimeTypes,
        containsAll(['image/jpeg', 'image/png', 'image/webp']),
      );

      insertionConfiguration.onContentInserted(
        KeyboardInsertedContent(
          mimeType: 'image/png',
          uri: 'content://clipboard/pasted.png',
          data: _pngBytes,
        ),
      );
      await tester.pumpAndSettle();

      expect(galleryPickerCalled, isFalse);
      expect(uploadedBytes, isNull);
      expect(find.byTooltip('Remove attachment'), findsOneWidget);
      expect(
        find.byWidgetPredicate(
          (widget) => widget is Image && widget.image is MemoryImage,
        ),
        findsOneWidget,
      );

      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _pumpUntilUpload(tester, () => sentContent != null);
      expect(sentContent, isNotNull);

      expect(busy, isTrue);
      delivery.completeError(Exception('First send failed'));
      await tester.pumpAndSettle();
      expect(busy, isFalse);
      expect(find.byTooltip('Remove attachment'), findsOneWidget);
      expect(uploadedBytes, _pngBytes);
      expect(uploadedMimeType, 'image/png');
      expect(sentContent, '\n![image](https://relay.example/media/pasted.png)');
      expect(sentMediaTags, hasLength(1));
      expect(
        sentMediaTags.single,
        contains('url https://relay.example/media/pasted.png'),
      );
    });

    testWidgets('iOS native context menu preserves defaults and pastes image', (
      tester,
    ) async {
      final menus = _captureNativeComposerMenus();
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      try {
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
          httpClient: http_testing.MockClient(
            (request) async => http.Response(
              jsonEncode({
                'url': 'https://relay.example/media/ios-native-paste.png',
                'sha256':
                    '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
                'size': 16,
                'type': 'image/png',
                'uploaded': 1,
              }),
              200,
            ),
          ),
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async => null,
          readClipboardImage: () async => _pngBytes,
        );
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            supportsShowingSystemContextMenu: true,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        final editableTextState = tester.state<EditableTextState>(
          find.byType(EditableText),
        );
        editableTextState.widget.controller.value = const TextEditingValue(
          text: 'Draft',
          selection: TextSelection(baseOffset: 0, extentOffset: 5),
        );
        await tester.pump();
        editableTextState.showToolbar();
        await tester.pumpAndSettle();
        final items = menus.last;
        final pasteImage = items.singleWhere(
          (item) => item['title'] == 'Paste Image',
        );
        expect(pasteImage['title'], 'Paste Image');
        expect(items.skip(1).any((item) => item['type'] != 'custom'), isTrue);
        await _nativeComposerMenuEvent('ContextMenu.onPerformCustomAction', [
          null,
          pasteImage['id'] as String,
        ]);
        await tester.pumpAndSettle();

        expect(find.byTooltip('Remove attachment'), findsOneWidget);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('iOS hides Paste Image when clipboard has no image', (
      tester,
    ) async {
      final menus = _captureNativeComposerMenus();
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      _setMockMediaUploadPlatformHandler((call) async {
        if (call.method == 'clipboardHasImage') return false;
        return null;
      });
      try {
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async => null,
        );
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            supportsShowingSystemContextMenu: true,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );
        await tester.pump();

        await _expandComposer(tester);
        final editableTextState = tester.state<EditableTextState>(
          find.byType(EditableText),
        );
        editableTextState.showToolbar();
        await tester.pumpAndSettle();
        expect(
          menus
              .expand((items) => items)
              .where((item) => item['title'] == 'Paste Image'),
          isEmpty,
        );
      } finally {
        _setMockMediaUploadPlatformHandler((call) async {
          switch (call.method) {
            case 'sanitizeImageForUpload':
              final arguments = call.arguments as Map<Object?, Object?>;
              return arguments['bytes'] as Uint8List;
            case 'transcodeImageToJpeg':
              return _pngBytes;
            case 'clipboardHasImage':
              return true;
            default:
              return null;
          }
        });
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('iOS adaptive Paste Image reads the clipboard into shared path', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      try {
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
          httpClient: http_testing.MockClient(
            (request) async => http.Response(
              jsonEncode({
                'url': 'https://relay.example/media/ios-paste.png',
                'sha256':
                    '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
                'size': 16,
                'type': 'image/png',
                'uploaded': 1,
              }),
              200,
            ),
          ),
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async => null,
          readClipboardImage: () async => _pngBytes,
        );
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        final editableTextState = tester.state<EditableTextState>(
          find.byType(EditableText),
        );
        editableTextState.showToolbar();
        await tester.pumpAndSettle();
        final menu = tester.widget<AdaptiveTextSelectionToolbar>(
          find.byType(AdaptiveTextSelectionToolbar),
        );
        final pasteImage = menu.buttonItems!.singleWhere(
          (item) => item.label == 'Paste Image',
        );
        pasteImage.onPressed!();
        await tester.pumpAndSettle();

        expect(find.byTooltip('Remove attachment'), findsOneWidget);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('shows an error when pasted image bytes are unavailable', (
      tester,
    ) async {
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async => null,
      );
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      final textField = tester.widget<TextField>(find.byType(TextField));
      textField.contentInsertionConfiguration!.onContentInserted(
        const KeyboardInsertedContent(
          mimeType: 'image/png',
          uri: 'content://clipboard/unavailable.png',
        ),
      );
      await tester.pump();

      expect(find.text('Unable to read pasted image'), findsOneWidget);
      expect(find.byTooltip('Remove attachment'), findsNothing);
    });

    testWidgets('iOS Paste Image reports an unavailable clipboard image', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      var busy = false;
      try {
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async => null,
          readClipboardImage: () async => null,
        );
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            draftMembers: const [],
            onSendingChanged: (value) => busy = value,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        final editableTextState = tester.state<EditableTextState>(
          find.byType(EditableText),
        );
        editableTextState.showToolbar();
        await tester.pumpAndSettle();
        final menu = tester.widget<AdaptiveTextSelectionToolbar>(
          find.byType(AdaptiveTextSelectionToolbar),
        );
        menu.buttonItems!
            .singleWhere((item) => item.label == 'Paste Image')
            .onPressed!();
        await tester.pumpAndSettle();

        expect(busy, isFalse);
        expect(find.text('Unable to read pasted image'), findsOneWidget);
        expect(find.byTooltip('Remove attachment'), findsNothing);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('does not add Paste Image to non-iOS context menus', (
      tester,
    ) async {
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async => null,
      );
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _expandComposer(tester);
      final editableTextState = tester.state<EditableTextState>(
        find.byType(EditableText),
      );
      editableTextState.showToolbar();
      await tester.pumpAndSettle();
      final menu = tester.widget<AdaptiveTextSelectionToolbar>(
        find.byType(AdaptiveTextSelectionToolbar),
      );

      expect(
        menu.buttonItems!.where((item) => item.label == 'Paste Image'),
        isEmpty,
      );
    });

    testWidgets('keeps the remove button pinned to the attachment corner', (
      tester,
    ) async {
      final keychain = nostr.Keys.generate();
      final nsec = keychain.nsec;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nsec,
        httpClient: http_testing.MockClient((request) async {
          return http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/test.png',
              'sha256':
                  '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
              'size': 16,
              'type': 'image/png',
              'uploaded': 1,
            }),
            200,
          );
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async =>
            XFile.fromData(_pngBytes, name: 'tiny.png'),
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      final removeButtonFinder = find.byTooltip('Remove attachment');

      expect(removeButtonFinder, findsOneWidget);

      final attachmentTopRight = tester.getTopRight(
        find
            .ancestor(of: removeButtonFinder, matching: find.byType(Container))
            .first,
      );
      final attachmentTopLeft = tester.getTopLeft(
        find
            .ancestor(of: removeButtonFinder, matching: find.byType(Container))
            .first,
      );
      final removeButtonCenter = tester.getCenter(removeButtonFinder);

      expect(
        attachmentTopRight.dx - removeButtonCenter.dx,
        lessThanOrEqualTo(16),
      );
      expect(
        removeButtonCenter.dy - attachmentTopLeft.dy,
        lessThanOrEqualTo(16),
      );
    });

    testWidgets('shows an upload error when gallery upload fails', (
      tester,
    ) async {
      final keychain = nostr.Keys.generate();
      final nsec = keychain.nsec;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nsec,
        httpClient: http_testing.MockClient((request) async {
          return http.Response('bad upload', 401);
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async =>
            XFile.fromData(_pngBytes, name: 'tiny.png'),
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'Keep this draft');
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _pumpUntilUpload(
        tester,
        () => find.textContaining('upload failed').evaluate().isNotEmpty,
      );
      await tester.pumpAndSettle();

      expect(find.textContaining('upload failed'), findsOneWidget);
      expect(find.text('Keep this draft'), findsOneWidget);
      expect(find.byTooltip('Remove attachment'), findsOneWidget);
    });

    testWidgets('shows a failed upload connection error with its name', (
      tester,
    ) async {
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nostr.Keys.generate().nsec,
        httpClient: http_testing.MockClient(
          (request) async => throw http.ClientException('Connection reset'),
        ),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async =>
            XFile.fromData(_pngBytes, name: 'tiny.png'),
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();
      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'Keep this draft');
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _pumpUntilUpload(
        tester,
        () => find.textContaining('Connection reset').evaluate().isNotEmpty,
      );
      await tester.pumpAndSettle();

      expect(
        find.textContaining('ClientException: Connection reset'),
        findsOneWidget,
      );
      expect(find.text('Keep this draft'), findsOneWidget);
    });

    for (final statusCode in [
      HttpStatus.unsupportedMediaType,
      HttpStatus.unprocessableEntity,
    ]) {
      testWidgets('shows friendly copy for a $statusCode upload response', (
        tester,
      ) async {
        final keychain = nostr.Keys.generate();
        final uploadService = MediaUploadService(
          baseUrl: 'https://relay.example',
          nsec: keychain.nsec,
          httpClient: http_testing.MockClient(
            (request) async => http.Response(
              '{"error":"media contains metadata or a non-canonical metadata channel"}',
              statusCode,
            ),
          ),
          pickGalleryVideo: () async => null,
          pickGalleryImage: () async =>
              XFile.fromData(_pngBytes, name: 'tiny.png'),
        );

        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _openSystemPhotoPicker(tester);
        await tester.pumpAndSettle();
        await _expandComposer(tester);
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        final error = find.text("We couldn't prepare this image for upload.");
        await _pumpUntilUpload(tester, () => error.evaluate().isNotEmpty);
        await tester.pumpAndSettle();

        expect(error, findsOneWidget);
        expect(find.textContaining('media contains metadata'), findsNothing);
        expect(find.textContaining('$statusCode'), findsNothing);
      });
    }

    testWidgets('adds a sanitized GIF attachment', (tester) async {
      final keychain = nostr.Keys.generate();
      final nsec = keychain.nsec;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nsec,
        httpClient: http_testing.MockClient((request) async {
          return http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/animated.gif',
              'sha256':
                  '4444444444444444444444444444444444444444444444444444444444444444',
              'size': request.bodyBytes.length,
              'type': 'image/gif',
              'uploaded': 1,
            }),
            200,
          );
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async =>
            XFile.fromData(_gifBytes, name: 'animated.gif'),
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Remove attachment'), findsOneWidget);
    });

    testWidgets('adds a selected non-member agent as a bot before sending', (
      tester,
    ) async {
      final agentPubkey = 'c' * 64;
      final signer = nostr.Keys.generate();
      final publishedEvents = <Map<String, dynamic>>[];
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: signer.nsec,
        pickGalleryImage: () async => null,
        pickGalleryVideo: () async => null,
      );
      String? sentContent;
      List<String> sentMentionPubkeys = const <String>[];

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          currentPubkey: signer.public,
          relayAgents: [
            AgentDirectoryEntry(
              pubkey: agentPubkey,
              displayName: 'Helper Bot',
              respondTo: 'anyone',
              channelIds: const ['shared-channel'],
            ),
          ],
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sentContent = content;
                sentMentionPubkeys = mentionPubkeys;
              },
        ),
      );

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      final session = container.read(relaySessionProvider.notifier);
      final socket = _RecordingRelaySocket(
        publishedEvents,
        session.debugHandleSocketMessageForTest,
      );
      session.debugAttachSocketForTest(socket);

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'hello @hel');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Helper Bot'));
      await tester.pumpAndSettle();
      expect(find.byIcon(BuzzIcons.bot), findsOneWidget);
      expect(
        find.byKey(const ValueKey('composer-agent-mention-chip')),
        findsOneWidget,
      );
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _inviteOutside(tester);
      await tester.pumpAndSettle();

      expect(sentContent, 'hello @Helper Bot');
      expect(sentMentionPubkeys, [agentPubkey]);
      final addMemberEvent = publishedEvents.singleWhere(
        (event) => event['kind'] == 9000,
      );
      expect(addMemberEvent['tags'], [
        ['h', 'channel-1'],
        ['p', agentPubkey],
        ['role', 'bot'],
      ]);
    });

    testWidgets('keeps edits made while a mentioned agent is being added', (
      tester,
    ) async {
      final agentPubkey = 'c' * 64;
      final signer = nostr.Keys.generate();
      final publishedEvents = <Map<String, dynamic>>[];
      final addMemberAcknowledgement = Completer<void>();
      String? sentContent;

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(signer.nsec),
          currentPubkey: signer.public,
          relayAgents: [
            AgentDirectoryEntry(
              pubkey: agentPubkey,
              displayName: 'Helper Bot',
              respondTo: 'anyone',
              channelIds: const ['shared-channel'],
            ),
          ],
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sentContent = content;
              },
        ),
      );

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      final session = container.read(relaySessionProvider.notifier);
      session.debugAttachSocketForTest(
        _RecordingRelaySocket(
          publishedEvents,
          session.debugHandleSocketMessageForTest,
          beforeAcknowledged: (event) async {
            if (event['kind'] == 9000) await addMemberAcknowledgement.future;
          },
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'hello @hel');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Helper Bot'));
      await tester.pumpAndSettle();
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await _inviteOutside(tester);
      await tester.pump();

      expect(
        publishedEvents.where((event) => event['kind'] == 9000),
        hasLength(1),
      );

      // The prompt took focus; reopen the composer to edit the draft.
      await tester.pump(const Duration(milliseconds: 200));
      await tester.tap(_collapsedInput);
      await tester.pump(const Duration(milliseconds: 200));
      await tester.enterText(find.byType(TextField), 'newer draft');
      addMemberAcknowledgement.complete();
      await tester.pumpAndSettle();

      // The draft changed while adding ran: send nothing, keep the draft.
      expect(sentContent, isNull);
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        'newer draft',
      );
    });

    testWidgets(
      'renders chips only for selected agents outside code and composition',
      (tester) async {
        final semantics = tester.ensureSemantics();
        final signer = nostr.Keys.generate();
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            relayAgents: [_testAgent('f' * 64)],
            channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {},
          ),
        );

        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), '@Helper Bot');
        await tester.pump();
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsNothing,
        );

        await tester.enterText(find.byType(TextField), '@hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsOneWidget,
        );
        expect(
          find.bySemanticsLabel('Agent mention: Helper Bot'),
          findsOneWidget,
        );
        expect(find.bySemanticsLabel('Helper Bot'), findsNothing);

        await tester.enterText(find.byType(TextField), '`@Helper Bot`');
        await tester.pump();
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsNothing,
        );

        // Text typed after a picked chip, even while the IME composes it,
        // leaves the chip drawn.
        await tester.enterText(find.byType(TextField), '@hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        await tester.enterText(find.byType(TextField), '@Helper Bot typing');
        final textField = tester.widget<TextField>(find.byType(TextField));
        textField.controller!.value = textField.controller!.value.copyWith(
          composing: const TextRange(start: 12, end: 18),
        );
        await tester.pump();
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsOneWidget,
        );

        // Backspace right after the chip removes the whole `@label`.
        textField.controller!.value = const TextEditingValue(
          text: '@Helper Bot typing',
          selection: TextSelection.collapsed(offset: 11),
        );
        await tester.pump();
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper Bo typing',
            selection: TextSelection.collapsed(offset: 10),
          ),
        );
        await tester.pump();
        expect(textField.controller!.text, ' typing');
        expect(textField.controller!.selection.baseOffset, 0);
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsNothing,
        );

        // A word left from after the chip steps over it, and a word delete
        // that runs past it removes the whole mention.
        await tester.enterText(find.byType(TextField), '@hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        textField.controller!.value = const TextEditingValue(
          text: '@Helper Bot typing',
          selection: TextSelection.collapsed(offset: 11),
        );
        await tester.pump();
        textField.controller!.selection = const TextSelection.collapsed(
          offset: 8,
        );
        await tester.pump();
        expect(textField.controller!.selection.baseOffset, 0);
        textField.controller!.selection = const TextSelection.collapsed(
          offset: 12,
        );
        await tester.pump();
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper typing',
            selection: TextSelection.collapsed(offset: 8),
          ),
        );
        await tester.pump();
        expect(textField.controller!.text, 'typing');
        expect(textField.controller!.selection.baseOffset, 0);

        // Gboard composes the word before the caret, here the chip's hidden
        // label. The chip still draws, and backspace still removes it whole.
        await tester.enterText(find.byType(TextField), '@hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        textField.controller!.value = const TextEditingValue(
          text: '@Helper Bot ',
          selection: TextSelection.collapsed(offset: 12),
        );
        await tester.pump();
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper Bot',
            selection: TextSelection.collapsed(offset: 11),
            composing: TextRange(start: 8, end: 11),
          ),
        );
        await tester.pump();
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsOneWidget,
        );
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper Bo',
            selection: TextSelection.collapsed(offset: 10),
            composing: TextRange(start: 8, end: 10),
          ),
        );
        await tester.pump();
        expect(textField.controller!.text, '');
        expect(textField.controller!.value.composing, TextRange.empty);

        // Two backspaces can arrive before a frame redraws the composer.
        // The second still removes the whole chip.
        await tester.enterText(find.byType(TextField), '@hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        textField.controller!.value = const TextEditingValue(
          text: '@Helper Bot ',
          selection: TextSelection.collapsed(offset: 12),
        );
        await tester.pump();
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper Bot',
            selection: TextSelection.collapsed(offset: 11),
          ),
        );
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper Bo',
            selection: TextSelection.collapsed(offset: 10),
          ),
        );
        await tester.pump();
        expect(textField.controller!.text, '');

        // A selection covering part of a chip grows to cover all of it, and
        // edits over a selection replace exactly the selection, so typed
        // text is kept and Cut removes only what it copies.
        Future<void> typeOver(TextSelection selected, String typed) async {
          await tester.enterText(find.byType(TextField), '@hel');
          await tester.pumpAndSettle();
          await tester.tap(find.text('Helper Bot'));
          await tester.pumpAndSettle();
          textField.controller!.value = const TextEditingValue(
            text: '@Helper Bot typing',
            selection: TextSelection.collapsed(offset: 18),
          );
          await tester.pump();
          expect(
            find.byKey(const ValueKey('composer-agent-mention-chip')),
            findsOneWidget,
          );
          textField.controller!.selection = selected;
          await tester.pump();
          final selection = textField.controller!.selection;
          tester.testTextInput.updateEditingValue(
            TextEditingValue(
              text: '@Helper Bot typing'.replaceRange(
                selection.start,
                selection.end,
                typed,
              ),
              selection: TextSelection.collapsed(
                offset: selection.start + typed.length,
              ),
            ),
          );
          await tester.pump();
        }

        await typeOver(
          const TextSelection(baseOffset: 0, extentOffset: 18),
          '@',
        );
        expect(textField.controller!.text, '@');
        await typeOver(
          const TextSelection(baseOffset: 5, extentOffset: 13),
          'x',
        );
        expect(textField.controller!.text, 'xyping');

        // A typed namesake of a picked chip stays plain text, and Undo after
        // typing its last letter restores the partial name instead of
        // removing the picked chip.
        await tester.enterText(find.byType(TextField), '@hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        textField.controller!.value = const TextEditingValue(
          text: '@Helper Bot @Helper Bo and some more words',
          selection: TextSelection.collapsed(offset: 22),
        );
        await tester.pump(const Duration(seconds: 1));
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '@Helper Bot @Helper Bot and some more words',
            selection: TextSelection.collapsed(offset: 23),
          ),
        );
        await tester.pump(const Duration(seconds: 1));
        expect(
          find.byKey(const ValueKey('composer-agent-mention-chip')),
          findsOneWidget,
        );
        // Moving the selection around a lot first changes nothing.
        for (var base = 24; base < 43; base++) {
          for (var extent = base + 1; extent <= 43; extent++) {
            textField.controller!.selection = TextSelection(
              baseOffset: base,
              extentOffset: extent,
            );
          }
        }
        textField.controller!.selection = const TextSelection.collapsed(
          offset: 23,
        );
        await tester.pump();
        // So do many later edits, undone back to the completed mention.
        const edits = 101;
        for (var i = 1; i <= edits; i++) {
          tester.testTextInput.updateEditingValue(
            TextEditingValue(
              text: '@Helper Bot @Helper Bot and some more words${'.' * i}',
              selection: TextSelection.collapsed(offset: 43 + i),
            ),
          );
          await tester.pump(const Duration(seconds: 1));
        }
        for (var i = 0; i < edits; i++) {
          await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
          await tester.sendKeyEvent(LogicalKeyboardKey.keyZ);
          await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
          await tester.pump();
        }
        expect(
          textField.controller!.text,
          '@Helper Bot @Helper Bot and some more words',
        );
        await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyZ);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
        await tester.pump();
        expect(
          textField.controller!.text,
          '@Helper Bot @Helper Bo and some more words',
        );

        // Text that is not drawn as a chip still deletes one character.
        await tester.enterText(find.byType(TextField), '`@Helper Bot`');
        await tester.pump();
        tester.testTextInput.updateEditingValue(
          const TextEditingValue(
            text: '`@Helper Bo`',
            selection: TextSelection.collapsed(offset: 11),
          ),
        );
        await tester.pump();
        expect(textField.controller!.text, '`@Helper Bo`');
        await tester.pump(const Duration(milliseconds: 250));
        semantics.dispose();
      },
    );

    group('outside-person sends', () {
      const maryJane = UserProfile(
        pubkey:
            'ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
        displayName: 'Mary Jane',
      );
      ChannelMember member(String pubkey) => ChannelMember(
        pubkey: pubkey,
        role: 'member',
        joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
      );

      Future<void> mentionMaryAndSend(WidgetTester tester) async {
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @Mary J');
        await tester.pump();
        await tester.pump(mentionSearchDebounce * 2);
        await tester.pumpAndSettle();
        await tester.tap(find.text('Mary Jane'));
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();
      }

      testWidgets('a stale DM participant is sent as a reference', (
        tester,
      ) async {
        final signer = nostr.Keys.generate();
        String? sentContent;
        List<String>? sentRecipients;
        List<List<String>>? sentTags;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            // Current membership no longer has Mary; the DM metadata lags.
            members: [member(signer.public), member('1' * 64)],
            channels: [
              _makeCurrentChannel(
                channelType: 'dm',
                participantPubkeys: [signer.public, '1' * 64, maryJane.pubkey],
              ),
            ],
            searchPeople: (query) async => [maryJane],
            onSend:
                (
                  content,
                  recipients, {
                  mediaTags = const <List<String>>[],
                }) async {
                  sentContent = content;
                  sentRecipients = recipients;
                  sentTags = mediaTags;
                },
          ),
        );
        await mentionMaryAndSend(tester);

        expect(find.byType(AlertDialog), findsNothing);
        expect(sentRecipients, isNot(contains(maryJane.pubkey)));
        expect(sentTags, contains(orderedEquals(['mention', maryJane.pubkey])));
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        expect(sentContent, 'hello @Mary Jane');
        // The picker has a portrait before the timeline has a hydrated profile.
        container.read(mentionSearchCacheProvider).put('Mary J', [
          UserProfile(
            pubkey: maryJane.pubkey,
            displayName: 'Mary Jane',
            avatarUrl: 'https://example.org/mary.png',
          ),
        ]);
        await tester.pumpWidget(
          UncontrolledProviderScope(
            container: container,
            child: MaterialApp(
              home: Scaffold(
                body: AppMarkdownTheme(
                  child: MessageContent(
                    content: sentContent!,
                    tags: sentTags!,
                    bubble: true,
                  ),
                ),
              ),
            ),
          ),
        );
        await tester.pump();
        final chip = tester.widget<MessageMentionPill>(
          find.byType(MessageMentionPill),
        );
        expect(chip.label, 'Mary Jane');
        expect(chip.pubkey, maryJane.pubkey);
        expect(chip.isAgent, isFalse);
        expect(
          tester.widget<AvatarImage>(find.byType(AvatarImage)).imageUrl,
          'https://example.org/mary.png',
        );
      });

      testWidgets('a DM without membership uses its participants and sends', (
        tester,
      ) async {
        final signer = nostr.Keys.generate();
        List<String>? sentRecipients;
        List<List<String>>? sentTags;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            loadMembers: () => Future.error(StateError('relay down')),
            channels: [
              _makeCurrentChannel(
                channelType: 'dm',
                participantPubkeys: [signer.public, '1' * 64],
              ),
            ],
            searchPeople: (query) async => [maryJane],
            onSend:
                (_, recipients, {mediaTags = const <List<String>>[]}) async {
                  sentRecipients = recipients;
                  sentTags = mediaTags;
                },
          ),
        );
        await mentionMaryAndSend(tester);

        expect(find.byType(AlertDialog), findsNothing);
        expect(sentRecipients, isNotNull);
        expect(sentRecipients, isNot(contains(maryJane.pubkey)));
        expect(sentTags, contains(orderedEquals(['mention', maryJane.pubkey])));
      });

      testWidgets('a DM opened before the channel list loads sends mentions', (
        tester,
      ) async {
        final signer = nostr.Keys.generate();
        final pat = '1' * 64;
        List<String>? sentRecipients;
        List<List<String>>? sentTags;
        var searches = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            members: [
              member(signer.public),
              ChannelMember(
                pubkey: pat,
                role: 'member',
                joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
                displayName: 'Pat Peer',
              ),
            ],
            // The DM was opened from its own metadata and roster while the
            // full channel list is still loading.
            stallChannels: true,
            openedAhead: _makeCurrentChannel(
              channelType: 'dm',
              participantPubkeys: [signer.public, pat],
            ),
            searchPeople: (query) async {
              if (query != 'Mary J') return const [];
              if (++searches == 1) throw StateError('relay down');
              return [maryJane];
            },
            onSend:
                (_, recipients, {mediaTags = const <List<String>>[]}) async {
                  sentRecipients = recipients;
                  sentTags = mediaTags;
                },
          ),
        );
        await _expandComposer(tester);
        // The picker searches the directory for people outside the DM, as it
        // does once the list has the DM, and keeps a failed search's retry.
        await tester.enterText(find.byType(TextField), '@Mary J');
        await tester.pump();
        await tester.pump(mentionSearchDebounce * 2);
        expect(
          find.byKey(const ValueKey('mention-search-error')),
          findsOneWidget,
        );
        await tester.tap(find.text('Retry'));
        await tester.pump();
        await tester.pump(mentionSearchDebounce * 2);
        expect(find.text('Mary Jane'), findsOneWidget);
        expect(find.text('not in conversation'), findsOneWidget);

        await tester.enterText(find.byType(TextField), '@Pat');
        await tester.pump();
        await tester.pumpAndSettle();
        await tester.tap(find.text('Pat Peer'));
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();

        expect(find.text('Not sent. Couldn’t check members.'), findsNothing);
        expect(sentRecipients, contains(pat));
        expect(sentTags, isNot(contains(orderedEquals(['mention', pat]))));
      });

      testWidgets('a failed member check keeps the draft and Retry sends', (
        tester,
      ) async {
        final signer = nostr.Keys.generate();
        var membersReady = false;
        var sendCount = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            loadMembers: () async {
              if (!membersReady) throw StateError('relay down');
              return [member(signer.public), member(maryJane.pubkey)];
            },
            channels: [_makeCurrentChannel()],
            searchPeople: (query) async => [maryJane],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {
              sendCount++;
            },
          ),
        );
        await mentionMaryAndSend(tester);

        expect(sendCount, 0);
        expect(find.text('Not sent. Couldn’t check members.'), findsOneWidget);
        final field = tester.widget<TextField>(find.byType(TextField));
        expect(field.controller!.text, 'hello @Mary Jane ');

        // The membership comes back, as after the relay's own retry.
        membersReady = true;
        ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        ).invalidate(channelMembersProvider('channel-1'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Retry'));
        await tester.pumpAndSettle();

        expect(sendCount, 1);
        expect(find.byType(AlertDialog), findsNothing);
      });

      testWidgets('Invite after a community switch adds nobody', (
        tester,
      ) async {
        final signer = nostr.Keys.generate();
        final publishedEvents = <Map<String, dynamic>>[];
        var sendCount = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            members: [member(signer.public)],
            channels: [_makeCurrentChannel()],
            searchPeople: (query) async => [maryJane],
            relayConfig: () => _SwitchableRelayConfigNotifier(
              RelayConfig(baseUrl: 'https://relay.example', nsec: signer.nsec),
            ),
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {
              sendCount++;
            },
          ),
        );
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        final session = container.read(relaySessionProvider.notifier);
        session.debugAttachSocketForTest(
          _RecordingRelaySocket(
            publishedEvents,
            session.debugHandleSocketMessageForTest,
          ),
        );

        await mentionMaryAndSend(tester);
        expect(find.byType(AlertDialog), findsOneWidget);

        // The community changes while the question is open.
        container
            .read(relayConfigProvider.notifier)
            .update(baseUrl: 'https://other.example', nsec: signer.nsec);
        await tester.pump();
        // The session reconnects to the new community, so an add sent now
        // would land there.
        session.debugAttachSocketForTest(
          _RecordingRelaySocket(
            publishedEvents,
            session.debugHandleSocketMessageForTest,
          ),
        );
        await _inviteOutside(tester);
        await tester.pumpAndSettle();

        expect(
          publishedEvents.where((event) => event['kind'] == 9000),
          isEmpty,
        );
        expect(sendCount, 0);
      });
    });

    group('an agent mentioned in a DM', () {
      final agentPubkey = 'd' * 64;
      final signer = nostr.Keys.generate();
      // The relay the composer's test configuration points at.
      const relayUrl = 'http://localhost:3000';
      const addsAgents = RelayInformation(
        author: null,
        extensions: {'buzz-dm-agents'},
      );
      ChannelMember me() => ChannelMember(
        pubkey: signer.public,
        role: 'member',
        joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
      );

      Future<({List<String>? recipients, List<List<String>>? tags})> send(
        WidgetTester tester, {
        required _DmAgentAdds actions,
        required List<ChannelMember> members,
        String? answer,
        Iterable<String> prompt = const [],
        Future<RelayInformation>? relay,
        MediaUploadService? uploadService,
        Object? sendFailure,
      }) async {
        List<String>? recipients;
        List<List<String>>? tags;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService ?? _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            members: members,
            relayAgents: [_testAgent(agentPubkey)],
            channels: [
              _makeCurrentChannel(channelType: 'dm'),
              _makeSharedMemberChannel(),
            ],
            overrides: [
              channelActionsProvider.overrideWithValue(actions),
              relayInformationProvider(
                relayUrl,
              ).overrideWith((ref) => relay ?? Future.value(addsAgents)),
            ],
            onSend: (_, mentions, {mediaTags = const <List<String>>[]}) async {
              if (sendFailure case final failure?) throw failure;
              recipients = mentions;
              tags = mediaTags;
            },
          ),
        );
        await tester.pumpAndSettle();
        if (uploadService != null) {
          await _openSystemPhotoPicker(tester);
          await tester.pumpAndSettle();
        }
        await _selectAndSendAgentMention(tester);
        if (answer == null) {
          expect(find.text('Mention agents outside this DM?'), findsNothing);
          return (recipients: recipients, tags: tags);
        }
        expect(find.text('Mention agents outside this DM?'), findsOneWidget);
        for (final text in prompt) {
          expect(find.textContaining(text), findsOneWidget);
        }
        await tester.tap(find.widgetWithText(TextButton, answer));
        await tester.pumpAndSettle();
        return (recipients: recipients, tags: tags);
      }

      testWidgets('reads relay information only once an outside agent is '
          'picked', (tester) async {
        var reads = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            members: [me()],
            relayAgents: [_testAgent(agentPubkey)],
            channels: [
              _makeCurrentChannel(channelType: 'dm'),
              _makeSharedMemberChannel(),
            ],
            overrides: [
              relayInformationProvider(relayUrl).overrideWith((ref) async {
                reads++;
                return addsAgents;
              }),
            ],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
          ),
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        expect(reads, 0);

        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        expect(reads, 1);
      });

      /// Mounts a DM composer whose relay information each read takes from
      /// [read], counting reads in the returned getter.
      Future<int Function()> mountDm(
        WidgetTester tester, {
        required Future<RelayInformation> Function() read,
        required _DmAgentAdds actions,
        void Function()? onSend,
      }) async {
        var reads = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            // One account across mounts, so a remount restores its draft.
            relayConfig: () => _SwitchableRelayConfigNotifier(
              RelayConfig(baseUrl: relayUrl, nsec: signer.nsec),
            ),
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            members: [me()],
            relayAgents: [_testAgent(agentPubkey)],
            channels: [
              _makeCurrentChannel(channelType: 'dm'),
              _makeSharedMemberChannel(),
            ],
            overrides: [
              channelActionsProvider.overrideWithValue(actions),
              relayInformationProvider(relayUrl).overrideWith((ref) {
                reads++;
                return read();
              }),
            ],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {
              onSend?.call();
            },
          ),
        );
        await tester.pumpAndSettle();
        return () => reads;
      }

      /// Picks the outside agent and taps Send, leaving the send's check
      /// pending: settling would run it past its wait.
      Future<void> pickAndTapSend(WidgetTester tester) async {
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pump();
      }

      testWidgets('offers Invite when relay information is still loading at '
          'send', (tester) async {
        final relay = Completer<RelayInformation>();
        final actions = _DmAgentAdds();
        await mountDm(tester, read: () => relay.future, actions: actions);
        await pickAndTapSend(tester);
        expect(find.text('Mention agents outside this DM?'), findsNothing);
        // The check shows as sending and owns the composer, which stays
        // editable; another tap or Enter asks nothing more.
        expect(find.byType(BuzzLoadingIndicator), findsOneWidget);
        expect(
          tester.widget<TextField>(find.byType(TextField)).readOnly,
          isFalse,
        );
        await tester.tap(find.byTooltip('Send'), warnIfMissed: false);
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pump();

        relay.complete(addsAgents);
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsOneWidget);
        expect(find.widgetWithText(TextButton, 'Invite'), findsOneWidget);

        // Dismissing the prompt releases the composer to send again.
        await tester.binding.handlePopRoute();
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsNothing);
        expect(find.byType(BuzzLoadingIndicator), findsNothing);
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsOneWidget);
        expect(actions.calls, isEmpty);
      });

      testWidgets('offers Invite once a reconnect rereads relay information', (
        tester,
      ) async {
        // Picked offline, so the first read fails; the reconnect's read is
        // still loading at send.
        final reconnected = Completer<RelayInformation>();
        final actions = _DmAgentAdds();
        late final int Function() reads;
        reads = await mountDm(
          tester,
          read: () => reads() == 1
              ? Future.error(const SocketException('offline'))
              : reconnected.future,
          actions: actions,
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        expect(reads(), 1);

        ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        ).invalidate(relayInformationProvider(relayUrl));
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pump();
        expect(reads(), 2);

        reconnected.complete(addsAgents);
        await tester.pumpAndSettle();
        expect(find.widgetWithText(TextButton, 'Invite'), findsOneWidget);
      });

      testWidgets('offers Invite for an outside agent in a restored draft', (
        tester,
      ) async {
        final actions = _DmAgentAdds();
        await mountDm(
          tester,
          read: () => Future.value(addsAgents),
          actions: actions,
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();

        // The app restarts with the draft saved, so nothing is picked again.
        await tester.pumpWidget(const SizedBox());
        final relay = Completer<RelayInformation>();
        final reads = await mountDm(
          tester,
          read: () => relay.future,
          actions: actions,
        );
        await _expandComposer(tester);
        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          startsWith('hello @Helper Bot'),
        );
        expect(reads(), 0);
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pump();
        expect(reads(), 1);

        relay.complete(addsAgents);
        await tester.pumpAndSettle();
        expect(find.widgetWithText(TextButton, 'Invite'), findsOneWidget);
      });

      testWidgets('a relay that never answers fails the send, keeping the '
          'draft', (tester) async {
        var sends = 0;
        final actions = _DmAgentAdds();
        await mountDm(
          tester,
          read: () => Completer<RelayInformation>().future,
          actions: actions,
          onSend: () => sends++,
        );
        await _selectAndSendAgentMention(tester);
        await tester.pump(const Duration(seconds: 5));
        await tester.pump();

        expect(
          find.text('Not sent. Couldn’t check if agents can join.'),
          findsOneWidget,
        );
        expect(find.text('Mention agents outside this DM?'), findsNothing);
        expect(sends, 0);
        expect(actions.calls, isEmpty);
        expect(
          tester.widget<TextField>(find.byType(TextField)).controller!.text,
          startsWith('hello @Helper Bot'),
        );
      });

      testWidgets('Retry reads a failed relay lookup again', (tester) async {
        final actions = _DmAgentAdds();
        late final int Function() reads;
        reads = await mountDm(
          tester,
          read: () => reads() == 1
              ? Future.error(const SocketException('offline'))
              : Future.value(addsAgents),
          actions: actions,
        );
        await _selectAndSendAgentMention(tester);
        expect(
          find.text('Not sent. Couldn’t check if agents can join.'),
          findsOneWidget,
        );
        expect(find.text('Mention agents outside this DM?'), findsNothing);

        await tester.tap(find.text('Retry'));
        await tester.pumpAndSettle();
        expect(reads(), 2);
        expect(find.widgetWithText(TextButton, 'Invite'), findsOneWidget);
      });

      /// Mounts a DM composer on [relay] whose text queues while offline,
      /// recording what is queued and sent, and counting relay reads.
      Future<
        ({
          List<({List<String> recipients, List<List<String>> tags})> queued,
          List<List<String>> sent,
          int Function() reads,
        })
      >
      mountQueueingDm(WidgetTester tester, _ConnectedRelay relay) async {
        final queued = <({List<String> recipients, List<List<String>> tags})>[];
        final sent = <List<String>>[];
        var reads = 0;
        await tester.pumpWidget(
          _buildComposeBar(
            relayConfig: () => _SwitchableRelayConfigNotifier(
              RelayConfig(baseUrl: relayUrl, nsec: signer.nsec),
            ),
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            members: [me()],
            relayAgents: [_testAgent(agentPubkey)],
            channels: [
              _makeCurrentChannel(channelType: 'dm'),
              _makeSharedMemberChannel(),
            ],
            overrides: [
              channelActionsProvider.overrideWithValue(_DmAgentAdds()),
              relaySessionProvider.overrideWith(() => relay),
              relayInformationProvider(relayUrl).overrideWith((ref) {
                reads++;
                return relay.state.status == SessionStatus.connected
                    ? Future.value(addsAgents)
                    : Future.error(const SocketException('offline'));
              }),
            ],
            onSend:
                (_, recipients, {mediaTags = const <List<String>>[]}) async {
                  sent.add(recipients);
                },
            onQueueText: (_, _, _, recipients, tags, {possiblySent}) async {
              queued.add((recipients: recipients, tags: tags));
            },
          ),
        );
        await tester.pumpAndSettle();
        return (queued: queued, sent: sent, reads: () => reads);
      }

      testWidgets('an offline DM text queues an outside agent as a reference, '
          'asking nothing', (tester) async {
        final dm = await mountQueueingDm(
          tester,
          _ConnectedRelay(status: SessionStatus.disconnected),
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        final readsBeforeSend = dm.reads();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();

        expect(dm.sent, isEmpty);
        expect(dm.queued, hasLength(1));
        expect(dm.queued.single.recipients, isNot(contains(agentPubkey)));
        expect(
          dm.queued.single.tags,
          contains(orderedEquals(['mention', agentPubkey])),
        );
        expect(dm.reads(), readsBeforeSend);
        expect(
          find.text('Not sent. Couldn’t check if agents can join.'),
          findsNothing,
        );
        expect(find.text('Mention agents outside this DM?'), findsNothing);
      });

      testWidgets('a restored DM text already claimed by the outbox queues '
          'again online, asking nothing', (tester) async {
        // A restart left the draft claimed for the outbox, so the send reuses
        // that claim even though the relay is connected.
        await _testPrefs.setString(
          'compose_drafts_v1:$relayUrl:${signer.public}',
          jsonEncode([
            {
              'key': 'channel-1',
              'channel_id': 'channel-1',
              'text': 'hello @Helper Bot ',
              'mentions': [
                {'start': 6, 'end': 17, 'pubkey': agentPubkey},
              ],
              'outbox_id': 'outbox-1',
              'updated_at': 1,
            },
          ]),
        );
        final dm = await mountQueueingDm(tester, _ConnectedRelay());
        await _expandComposer(tester);
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();

        expect(dm.sent, isEmpty);
        expect(dm.queued, hasLength(1));
        expect(
          dm.queued.single.tags,
          contains(orderedEquals(['mention', agentPubkey])),
        );
        expect(dm.reads(), 0);
        expect(find.text('Mention agents outside this DM?'), findsNothing);
      });

      testWidgets('a DM text picked offline and sent after reconnecting asks '
          'about the agent', (tester) async {
        final relay = _ConnectedRelay(status: SessionStatus.disconnected);
        final dm = await mountQueueingDm(tester, relay);
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();

        // The reconnect rereads relay information, as the provider does
        // (see relay_information_test.dart).
        relay.setStatus(SessionStatus.connected);
        ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        ).invalidate(relayInformationProvider(relayUrl));
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();

        expect(dm.queued, isEmpty);
        expect(dm.reads(), 2);
        expect(find.widgetWithText(TextButton, 'Invite'), findsOneWidget);
      });

      testWidgets('an edit while the relay lookup is pending sends nothing and '
          'asks nothing', (tester) async {
        var sends = 0;
        final relay = Completer<RelayInformation>();
        final actions = _DmAgentAdds();
        await mountDm(
          tester,
          read: () => relay.future,
          actions: actions,
          onSend: () => sends++,
        );
        await pickAndTapSend(tester);
        final field = tester.widget<TextField>(find.byType(TextField));
        field.controller!.text = '${field.controller!.text}more';
        await tester.pump();
        // The edit releases the check's hold, so the new draft can send.
        expect(find.byType(BuzzLoadingIndicator), findsNothing);

        relay.complete(addsAgents);
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsNothing);
        expect(find.text('Not sent. Message changed.'), findsOneWidget);
        expect(sends, 0);
        expect(actions.calls, isEmpty);
        expect(field.controller!.text, endsWith('more'));
      });

      testWidgets('a send without an outside agent never reads the relay', (
        tester,
      ) async {
        var sends = 0;
        final reads = await mountDm(
          tester,
          read: () => Completer<RelayInformation>().future,
          actions: _DmAgentAdds(),
          onSend: () => sends++,
        );
        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello there');
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await tester.pumpAndSettle();
        expect(sends, 1);
        expect(reads(), 0);
      });

      /// Records a voice note, mentions the outside agent, sends, and taps
      /// Invite on the prompt that asks about it.
      Future<File> recordThenInvite(
        WidgetTester tester, {
        required _DmAgentAdds actions,
        void Function(List<List<String>> mediaTags)? onSend,
      }) async {
        final recording = File(
          '${Directory.systemTemp.createTempSync('invite').path}/note.m4a',
        )..writeAsBytesSync(const [1, 2, 3]);
        addTearDown(() {
          if (recording.parent.existsSync()) {
            recording.parent.deleteSync(recursive: true);
          }
        });
        // Real file work below also wakes the connectivity stream.
        const connectivity = MethodChannel(
          'dev.fluttercommunity.plus/connectivity_status',
        );
        final messenger = tester.binding.defaultBinaryMessenger;
        messenger.setMockMethodCallHandler(connectivity, (_) async => null);
        addTearDown(
          () => messenger.setMockMethodCallHandler(connectivity, null),
        );
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _FakeVoiceNoteUploadService(),
            voiceNoteRecorderFactory: () =>
                _FakeVoiceNoteRecorder(path: recording.path),
            currentPubkey: signer.public,
            members: [me()],
            relayAgents: [_testAgent(agentPubkey)],
            channels: [
              _makeCurrentChannel(channelType: 'dm'),
              _makeSharedMemberChannel(),
            ],
            overrides: [
              channelActionsProvider.overrideWithValue(actions),
              relayInformationProvider(
                relayUrl,
              ).overrideWith((ref) async => addsAgents),
            ],
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async =>
                onSend?.call(mediaTags),
          ),
        );
        await _expandComposer(tester);
        await _openAttachmentMenu(tester);
        await tester.tap(find.text('Voice note'));
        await tester.pumpAndSettle();
        await tester.tap(
          find.byKey(const ValueKey('voice-note-recorder-stop')),
        );
        await tester.pumpAndSettle();
        await _selectAndSendAgentMention(tester);
        await tester.tap(find.widgetWithText(TextButton, 'Invite'));
        await tester.pump();
        expect(actions.calls, hasLength(1));
        return recording;
      }

      testWidgets('nothing closes the prompt while the invite runs', (
        tester,
      ) async {
        final relayAnswer = Completer<void>();
        final actions = _DmAgentAdds(gate: relayAnswer.future);
        await recordThenInvite(tester, actions: actions);
        expect(find.text('Inviting…'), findsOneWidget);

        await tester.binding.handlePopRoute();
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsOneWidget);
        await tester.tapAt(const Offset(4, 4));
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsOneWidget);
        await tester.tap(find.text('Inviting…'), warnIfMissed: false);
        await tester.tap(find.text('Do nothing'), warnIfMissed: false);
        await tester.pumpAndSettle();

        expect(find.text('Mention agents outside this DM?'), findsOneWidget);
        expect(find.byType(ComposeBar), findsOneWidget);
        expect(actions.calls, hasLength(1));
        relayAnswer.complete();
        await tester.pumpAndSettle();
      });

      testWidgets('an invite with no answer keeps the draft and its files', (
        tester,
      ) async {
        var sends = 0;
        final relayAnswer = Completer<void>();
        final actions = _DmAgentAdds(gate: relayAnswer.future);
        final recording = await recordThenInvite(
          tester,
          actions: actions,
          onSend: (_) => sends++,
        );

        await tester.pump(const Duration(seconds: 15));
        await tester.pumpAndSettle();
        expect(find.text('Mention agents outside this DM?'), findsNothing);
        expect(
          find.text('Not sent. The invite didn’t finish in time. Try again.'),
          findsOneWidget,
        );
        expect(sends, 0);
        expect(recording.existsSync(), isTrue);
        expect(
          find.byKey(const ValueKey('composer-voice-note-remove')),
          findsOneWidget,
        );
        expect(
          find.textContaining('hello', findRichText: true),
          findsOneWidget,
        );
        expect(find.byType(MessageMentionPill), findsOneWidget);

        // The add the prompt gave up on never leaves once the relay frees it.
        relayAnswer.complete();
        await tester.pumpAndSettle();
        expect(actions.published, 0);
      });

      testWidgets('a page opened over the prompt during the invite stays', (
        tester,
      ) async {
        var sends = 0;
        final relayAnswer = Completer<void>();
        final actions = _DmAgentAdds(gate: relayAnswer.future);
        final recording = await recordThenInvite(
          tester,
          actions: actions,
          onSend: (_) => sends++,
        );
        // A notification tap opens a page above the prompt mid-add.
        unawaited(
          Navigator.of(
            tester.element(find.text('Mention agents outside this DM?')),
            rootNavigator: true,
          ).push(
            MaterialPageRoute<void>(
              builder: (_) => const Scaffold(body: Text('Other page')),
            ),
          ),
        );
        await tester.pumpAndSettle();

        relayAnswer.complete();
        await tester.pumpAndSettle();
        expect(find.text('Other page'), findsOneWidget);
        expect(
          find.text('Mention agents outside this DM?', skipOffstage: false),
          findsNothing,
        );
        expect(find.text('Added to the DM. Not sent.'), findsOneWidget);
        expect(sends, 0);
        expect(recording.existsSync(), isTrue);
      });

      testWidgets('a draft changed during the invite is kept, not sent', (
        tester,
      ) async {
        var sends = 0;
        final relayAnswer = Completer<void>();
        final actions = _DmAgentAdds(gate: relayAnswer.future);
        final recording = await recordThenInvite(
          tester,
          actions: actions,
          onSend: (_) => sends++,
        );
        // A share appends to the stored draft while the prompt is open.
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        final stored = container.read(composeDraftsProvider).single;
        container
            .read(composeDraftsProvider.notifier)
            .save(
              key: stored.key,
              channelId: stored.channelId,
              text: '${stored.text}and more',
              mentions: stored.mentions,
            );
        await tester.pump();

        relayAnswer.complete();
        await tester.pumpAndSettle();
        expect(
          find.text('Added to the DM. Not sent. Message changed.'),
          findsOneWidget,
        );
        expect(sends, 0);
        expect(recording.existsSync(), isTrue);
        expect(
          find.byKey(const ValueKey('composer-voice-note-remove')),
          findsOneWidget,
        );
        // The collapsed composer holds the newer draft.
        expect(
          find.textContaining('and more', findRichText: true),
          findsOneWidget,
        );
      });

      testWidgets('a refused invite keeps the recording', (tester) async {
        var sends = 0;
        final actions = _DmAgentAdds(refusal: Exception(dmAgentsOnlyMessage));
        final recording = await recordThenInvite(
          tester,
          actions: actions,
          onSend: (_) => sends++,
        );
        await tester.pumpAndSettle();

        expect(find.text('Not sent. $dmAgentsOnlyMessage'), findsOneWidget);
        expect(sends, 0);
        expect(recording.existsSync(), isTrue);
        expect(
          find.byKey(const ValueKey('composer-voice-note-remove')),
          findsOneWidget,
        );
      });

      testWidgets('an accepted invite sends the queued voice note', (
        tester,
      ) async {
        final delivered = Completer<List<List<String>>>();
        await recordThenInvite(
          tester,
          actions: _DmAgentAdds(),
          onSend: delivered.complete,
        );
        await _pumpUntilUpload(tester, () => delivered.isCompleted);
        await tester.pumpAndSettle();

        expect(
          (await delivered.future).single,
          contains('url https://relay.example/media/voice-note.mp4'),
        );
        expect(find.byType(SnackBar), findsNothing);
      });

      testWidgets('joins this DM in place when invited', (tester) async {
        final actions = _DmAgentAdds();
        final sent = await send(
          tester,
          actions: actions,
          members: [me()],
          answer: 'Invite',
          prompt: ['where it can read earlier messages'],
        );

        expect(actions.calls.single.channelId, 'channel-1');
        expect(actions.calls.single.pubkeys, [agentPubkey]);
        expect(sent.recipients, contains(agentPubkey));
      });

      testWidgets('a refused add keeps the draft and sends nothing', (
        tester,
      ) async {
        final actions = _DmAgentAdds(refusal: Exception(dmAgentsOnlyMessage));
        final sent = await send(
          tester,
          actions: actions,
          members: [me()],
          answer: 'Invite',
        );

        expect(actions.calls, hasLength(1));
        expect(find.text('Not sent. $dmAgentsOnlyMessage'), findsOneWidget);
        expect(sent.recipients, isNull);
        // The collapsed composer still holds the draft, mention and all.
        expect(
          find.textContaining('hello', findRichText: true),
          findsOneWidget,
        );
        expect(find.byType(MessageMentionPill), findsOneWidget);
      });

      for (final lost in [
        RelayAckTimeoutError('no ack'),
        RelayAckLostError(),
      ]) {
        testWidgets('an unanswered add is unconfirmed: ${lost.runtimeType}', (
          tester,
        ) async {
          final sent = await send(
            tester,
            actions: _DmAgentAdds(refusal: lost),
            members: [me()],
            answer: 'Invite',
          );

          expect(
            find.text('Not sent. The invite is unconfirmed.'),
            findsOneWidget,
          );
          expect(sent.recipients, isNull);
        });
      }

      testWidgets(
        'a refused add keeps the attachment, uploading nothing first',
        (tester) async {
          var uploads = 0;
          final uploadService = MediaUploadService(
            baseUrl: 'https://relay.example',
            nsec: signer.nsec,
            httpClient: http_testing.MockClient((request) async {
              uploads += 1;
              return http.Response('{}', 500);
            }),
            pickGalleryVideo: () async => null,
            pickGalleryImage: () async =>
                XFile.fromData(_pngBytes, name: 'tiny.png'),
          );
          final actions = _DmAgentAdds(refusal: Exception(dmAgentsOnlyMessage));
          final sent = await send(
            tester,
            actions: actions,
            members: [me()],
            answer: 'Invite',
            uploadService: uploadService,
          );

          expect(actions.calls, hasLength(1));
          expect(find.text('Not sent. $dmAgentsOnlyMessage'), findsOneWidget);
          expect(sent.recipients, isNull);
          expect(uploads, 0);
          expect(find.byTooltip('Remove attachment'), findsOneWidget);
          expect(
            find.textContaining('hello', findRichText: true),
            findsOneWidget,
          );
          expect(find.byType(MessageMentionPill), findsOneWidget);
        },
      );

      testWidgets('says the agent joined when the send then fails', (
        tester,
      ) async {
        final actions = _DmAgentAdds();
        final sent = await send(
          tester,
          actions: actions,
          members: [me()],
          answer: 'Invite',
          sendFailure: RelayNotConnectedError(),
        );

        expect(actions.calls, hasLength(1));
        expect(sent.recipients, isNull);
        expect(
          find.text('Added to the DM. Not sent. No connection.'),
          findsOneWidget,
        );
      });

      for (final (state, relay) in [
        (
          'advertises no extensions',
          const RelayInformation(author: null, extensions: {}),
        ),
        (
          'advertises other extensions only',
          const RelayInformation(author: null, extensions: {'nip-cl'}),
        ),
      ]) {
        testWidgets('is a reference where the relay $state', (tester) async {
          final actions = _DmAgentAdds();
          final sent = await send(
            tester,
            actions: actions,
            members: [me()],
            answer: 'Send anyway',
            relay: Future.value(relay),
            prompt: ['You can’t add agents to this DM.'],
          );

          expect(find.widgetWithText(TextButton, 'Invite'), findsNothing);
          expect(actions.calls, isEmpty);
          expect(sent.recipients, isNot(contains(agentPubkey)));
          expect(sent.tags, contains(orderedEquals(['mention', agentPubkey])));
        });
      }

      testWidgets('is a reference in the relay moderation DM', (tester) async {
        final relayAuthor = 'f' * 64;
        final actions = _DmAgentAdds();
        final sent = await send(
          tester,
          actions: actions,
          members: [
            me(),
            ChannelMember(
              pubkey: relayAuthor,
              role: 'member',
              joinedAt: DateTime.fromMillisecondsSinceEpoch(1000),
            ),
          ],
          answer: 'Send anyway',
          relay: Future.value(
            RelayInformation(
              author: relayAuthor,
              extensions: const {'buzz-dm-agents'},
            ),
          ),
        );

        expect(actions.calls, isEmpty);
        expect(sent.tags, contains(orderedEquals(['mention', agentPubkey])));
      });

      testWidgets('is a reference in a DM the sender cannot add to', (
        tester,
      ) async {
        final actions = _DmAgentAdds();
        final sent = await send(
          tester,
          actions: actions,
          members: const [],
          answer: 'Send anyway',
          prompt: ['You can’t add agents to this DM.'],
        );

        expect(find.widgetWithText(TextButton, 'Invite'), findsNothing);
        expect(actions.calls, isEmpty);
        expect(sent.recipients, isNot(contains(agentPubkey)));
        expect(sent.tags, contains(orderedEquals(['mention', agentPubkey])));
      });
    });

    testWidgets('a new Solo draft sends a mentioned agent as a reference', (
      tester,
    ) async {
      final agentPubkey = 'd' * 64;
      List<String>? recipients;
      List<List<String>>? tags;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(nostr.Keys.generate().nsec),
          draftMembers: const [],
          relayAgents: [_testAgent(agentPubkey)],
          channels: [_makeSharedMemberChannel()],
          onSend: (_, mentions, {mediaTags = const <List<String>>[]}) async {
            recipients = mentions;
            tags = mediaTags;
          },
        ),
      );
      await _selectAndSendAgentMention(tester);

      expect(find.text('Mention agents outside this DM?'), findsNothing);
      expect(recipients, isNot(contains(agentPubkey)));
      expect(tags, contains(orderedEquals(['mention', agentPubkey])));
    });

    testWidgets('waits for current member data before adding an agent', (
      tester,
    ) async {
      final agentPubkey = 'e' * 64;
      final signer = nostr.Keys.generate();
      final membersCompleter = Completer<List<ChannelMember>>();
      final publishedEvents = <Map<String, dynamic>>[];
      var didSend = false;

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(signer.nsec),
          currentPubkey: signer.public,
          membersFuture: membersCompleter.future,
          relayAgents: [_testAgent(agentPubkey)],
          channels: [_makeCurrentChannel(), _makeSharedMemberChannel()],
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                didSend = true;
              },
        ),
      );

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      final session = container.read(relaySessionProvider.notifier);
      final socket = _RecordingRelaySocket(
        publishedEvents,
        session.debugHandleSocketMessageForTest,
      );
      session.debugAttachSocketForTest(socket);

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'hello @hel');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Helper Bot'));
      await tester.pumpAndSettle();
      await tester.tap(find.byIcon(BuzzIcons.arrowUp));
      await tester.pump();

      expect(didSend, isFalse);
      expect(publishedEvents.where((event) => event['kind'] == 9000), isEmpty);

      membersCompleter.complete([
        ChannelMember(
          pubkey: agentPubkey,
          role: 'admin',
          joinedAt: DateTime(2024),
        ),
      ]);
      await tester.pumpAndSettle();

      expect(didSend, isTrue);
      expect(publishedEvents.where((event) => event['kind'] == 9000), isEmpty);
    });

    testWidgets(
      'adds the agent in a private channel when the sender is a plain member',
      (tester) async {
        final agentPubkey = 'a' * 64;
        final signer = nostr.Keys.generate();
        final publishedEvents = <Map<String, dynamic>>[];
        var didSend = false;
        List<String> sentMentionPubkeys = const <String>[];
        List<List<String>> sentMediaTags = const <List<String>>[];

        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _testUploadService(signer.nsec),
            currentPubkey: signer.public,
            // Plain member of a private channel: ordinary member and bot
            // additions are permitted; elevated-role grants still are not.
            members: [
              ChannelMember(
                pubkey: signer.public,
                role: 'member',
                joinedAt: DateTime(2024),
              ),
            ],
            relayAgents: [_testAgent(agentPubkey)],
            channels: [
              _makeCurrentChannel(visibility: 'private'),
              _makeSharedMemberChannel(),
            ],
            onSend:
                (
                  content,
                  mentionPubkeys, {
                  mediaTags = const <List<String>>[],
                }) async {
                  didSend = true;
                  sentMentionPubkeys = mentionPubkeys;
                  sentMediaTags = mediaTags;
                },
          ),
        );

        final container = ProviderScope.containerOf(
          tester.element(find.byType(ComposeBar)),
        );
        final session = container.read(relaySessionProvider.notifier);
        final socket = _RecordingRelaySocket(
          publishedEvents,
          session.debugHandleSocketMessageForTest,
        );
        session.debugAttachSocketForTest(socket);

        await _expandComposer(tester);
        await tester.enterText(find.byType(TextField), 'hello @hel');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Helper Bot'));
        await tester.pumpAndSettle();
        await tester.tap(find.byIcon(BuzzIcons.arrowUp));
        await _inviteOutside(tester);
        await tester.pumpAndSettle();

        expect(didSend, isTrue);
        expect(
          publishedEvents.where((event) => event['kind'] == 9000),
          hasLength(1),
        );
        expect(sentMentionPubkeys, contains(agentPubkey));
        expect(
          sentMediaTags,
          isNot(contains(orderedEquals(['mention', agentPubkey]))),
        );
        expect(find.text(privateChannelAddDeniedMessage), findsNothing);
      },
    );

    testWidgets('adds a sanitized animated PNG attachment', (tester) async {
      final keychain = nostr.Keys.generate();
      final nsec = keychain.nsec;
      final uploadService = MediaUploadService(
        baseUrl: 'https://relay.example',
        nsec: nsec,
        httpClient: http_testing.MockClient((request) async {
          return http.Response(
            jsonEncode({
              'url': 'https://relay.example/media/animated.png',
              'sha256':
                  '5555555555555555555555555555555555555555555555555555555555555555',
              'size': request.bodyBytes.length,
              'type': 'image/png',
              'uploaded': 1,
            }),
            200,
          );
        }),
        pickGalleryVideo: () async => null,
        pickGalleryImage: () async =>
            XFile.fromData(_apngBytes, name: 'animated.png'),
      );

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {},
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Remove attachment'), findsOneWidget);
    });

    testWidgets('selects a video through Photos and uploads video', (
      tester,
    ) async {
      final pickedVideo = XFile.fromData(
        Uint8List.fromList([0, 1, 2, 3]),
        mimeType: 'video/mp4',
        name: 'clip.mp4',
      );
      final uploadService = _FakeVideoUploadService(pickedVideo);

      String? sentContent;
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sentContent = content;
              },
        ),
      );

      await _openSystemPhotoPicker(tester);
      await tester.pumpAndSettle();

      expect(find.byIcon(BuzzIcons.video), findsOneWidget);

      final sendButton = find
          .ancestor(
            of: find.byIcon(BuzzIcons.arrowUp),
            matching: find.byType(IconButton),
          )
          .hitTestable();
      expect(sendButton, findsOneWidget);
      await tester.tap(sendButton);
      await tester.pumpAndSettle();

      expect(uploadService.uploadedVideo, same(pickedVideo));
      expect(sentContent, '\n![video](https://relay.example/media/test.mp4)');
    });

    testWidgets('records, previews, uploads, and sends a voice note', (
      tester,
    ) async {
      final recorder = _FakeVoiceNoteRecorder();
      final uploadService = _FakeVoiceNoteUploadService();
      var playerCount = 0;
      String? sentContent;
      List<List<String>> sentMediaTags = const [];

      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          viewPadding: const EdgeInsets.only(bottom: 34),
          voiceNoteRecorderFactory: () => recorder,
          voiceNotePlayerFactory: () {
            playerCount++;
            return _FakeVoiceNotePlayer();
          },
          onSend:
              (
                content,
                mentionPubkeys, {
                mediaTags = const <List<String>>[],
              }) async {
                sentContent = content;
                sentMediaTags = mediaTags;
              },
        ),
      );

      await _expandComposer(tester);
      await tester.enterText(find.byType(TextField), 'Keep this draft');
      await _openAttachmentMenu(tester);
      expect(find.text('Voice note'), findsOneWidget);
      await tester.tap(find.text('Voice note'));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 100));

      final transitioningDecoration =
          tester
                  .widget<Container>(
                    find.byKey(const ValueKey('composer-surface')),
                  )
                  .decoration
              as BoxDecoration;
      final transitioningRadius =
          (transitioningDecoration.borderRadius! as BorderRadius).topLeft.x;
      expect(transitioningRadius, greaterThan(Radii.dialog));
      expect(transitioningRadius, lessThan(Radii.full));
      await tester.pumpAndSettle();

      expect(recorder.started, isTrue);
      expect(find.byKey(const ValueKey('voice-note-recorder')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('voice-note-recorder-close')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('voice-note-recorder-stop')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('voice-note-waveform')), findsOneWidget);
      expect(find.byType(TextField), findsNothing);
      expect(find.byIcon(BuzzIcons.arrowUp), findsNothing);
      expect(find.byTooltip('Add attachment'), findsNothing);

      final recordingWidth = tester
          .getSize(find.byKey(const ValueKey('composer-width-transition')))
          .width;
      expect(recordingWidth, closeTo(744, 0.5));
      final recordingOuterGutter = tester.widget<Padding>(
        find.byKey(const ValueKey('composer-recording-outer-gutter')),
      );
      expect(
        recordingOuterGutter.padding,
        const EdgeInsets.symmetric(horizontal: 16),
      );
      final recordingPosition = tester.widget<Transform>(
        find.byKey(const ValueKey('composer-position-transition')),
      );
      expect(
        recordingPosition.transform.getTranslation().y,
        Grid.twelve + Grid.quarter,
      );
      final composerDecoration =
          tester
                  .widget<Container>(
                    find.byKey(const ValueKey('composer-surface')),
                  )
                  .decoration
              as BoxDecoration;
      final recordingComposer = tester.widget<Container>(
        find.byKey(const ValueKey('composer-surface')),
      );
      expect(
        tester.widget(find.byKey(const ValueKey('voice-note-recorder'))),
        isA<Row>(),
      );
      expect(
        composerDecoration.borderRadius,
        BorderRadius.circular(Radii.full),
      );
      expect(
        recordingComposer.padding,
        const EdgeInsets.symmetric(horizontal: 12, vertical: 9),
      );

      final initialWaveform = tester.widget<VoiceNoteWaveform>(
        find.byType(VoiceNoteWaveform),
      );
      expect(initialWaveform.progress, 1);
      expect(initialWaveform.samples.first, 0);
      expect(initialWaveform.samples.last, 0.72);

      for (var index = 0; index < 130; index += 1) {
        recorder.emit(index == 129 ? 0.99 : 0.1);
      }
      await tester.pump(const Duration(milliseconds: 100));
      final waveform = tester.widget<VoiceNoteWaveform>(
        find.byType(VoiceNoteWaveform),
      );
      expect(waveform.samples.last, 0.99);
      final updatedRecordingPosition = tester.widget<Transform>(
        find.byKey(const ValueKey('composer-position-transition')),
      );
      expect(
        updatedRecordingPosition.transform.getTranslation().y,
        recordingPosition.transform.getTranslation().y,
      );

      await tester.tap(find.byKey(const ValueKey('voice-note-recorder-stop')));
      await tester.pumpAndSettle();
      expect(playerCount, 1);

      expect(
        find.byKey(const ValueKey('composer-voice-note-remove')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('voice-note-playback-rate')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('voice-note-play-pause-icon-play')),
        findsOneWidget,
      );
      await tester.tap(find.byKey(const ValueKey('voice-note-play-pause')));
      await tester.pump();
      expect(
        tester
            .widget<VoiceNotePlayPauseIcon>(find.byType(VoiceNotePlayPauseIcon))
            .isPlaying,
        isTrue,
      );
      await tester.pump(const Duration(milliseconds: 160));
      expect(
        find.byKey(const ValueKey('voice-note-play-pause-icon-pause')),
        findsOneWidget,
      );
      final composerVoiceNote = tester.widget<Container>(
        find.byKey(
          const ValueKey('voice-note-attachment:/tmp/voice-note-test.m4a'),
        ),
      );
      final voiceNoteDecoration =
          composerVoiceNote.decoration! as BoxDecoration;
      expect(
        voiceNoteDecoration.borderRadius,
        BorderRadius.circular(Radii.dialog + Grid.quarter - Grid.twelve),
      );
      final previewComposer = tester.widget<Container>(
        find.byKey(const ValueKey('composer-surface')),
      );
      expect(
        previewComposer.padding,
        const EdgeInsets.symmetric(horizontal: 12, vertical: 9),
      );
      final previewComposerDecoration =
          previewComposer.decoration! as BoxDecoration;
      final previewOuterRadius =
          (previewComposerDecoration.borderRadius! as BorderRadius).topLeft.x;
      final previewInnerRadius =
          (voiceNoteDecoration.borderRadius! as BorderRadius).topLeft.x;
      expect(previewOuterRadius - previewInnerRadius, Grid.twelve);
      final waveformRect = tester.getRect(find.byType(VoiceNoteWaveform));
      final playRect = tester.getRect(
        find.byKey(const ValueKey('voice-note-play-pause')),
      );
      final removeRect = tester.getRect(
        find.byKey(const ValueKey('composer-voice-note-remove')),
      );
      expect(waveformRect.left - playRect.right, Grid.xxs);
      expect(removeRect.left - waveformRect.right, Grid.xxs);
      expect(
        tester
            .widget<FractionallySizedBox>(
              find.byKey(const ValueKey('composer-width-transition')),
            )
            .widthFactor,
        1,
      );
      expect(
        tester
            .getSize(
              find.byKey(
                const ValueKey(
                  'voice-note-attachment:/tmp/voice-note-test.m4a',
                ),
              ),
            )
            .width,
        greaterThan(320),
      );
      expect(
        tester
            .getSize(find.byKey(const ValueKey('composer-width-transition')))
            .width,
        recordingWidth,
      );
      final sendButton = find
          .ancestor(
            of: find.byIcon(BuzzIcons.arrowUp),
            matching: find.byType(IconButton),
          )
          .hitTestable();
      await tester.tap(sendButton);
      await tester.pumpAndSettle();

      expect(
        uploadService.uploadedRecording?.duration,
        const Duration(seconds: 3),
      );
      expect(
        sentContent,
        'Keep this draft\n'
        '[voice-note-test.mp4](https://relay.example/media/voice-note.mp4)',
      );
      expect(
        sentMediaTags.single,
        containsAll([
          'm video/mp4',
          'duration 3.0',
          'filename voice-note-test.mp4',
        ]),
      );
    });

    testWidgets('community switch cancels pending voice-note startup', (
      tester,
    ) async {
      final signer = nostr.Keys.generate();
      final recorder = _DelayedVoiceNoteRecorder();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _testUploadService(signer.nsec),
          currentPubkey: signer.public,
          relayConfig: () => _SwitchableRelayConfigNotifier(
            RelayConfig(baseUrl: 'https://relay.example', nsec: signer.nsec),
          ),
          voiceNoteRecorderFactory: () => recorder,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('voice-note-recorder')), findsOneWidget);

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ComposeBar)),
      );
      container
          .read(relayConfigProvider.notifier)
          .update(baseUrl: 'https://other.example', nsec: signer.nsec);
      expect(
        container.read(relayConfigProvider).baseUrl,
        'https://other.example',
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('voice-note-recorder')), findsNothing);
      expect(recorder.cancelled, isTrue);
      recorder.startup.complete();
      await tester.pumpAndSettle();
      expect(recorder.started, isFalse);
      expect(recorder.disposed, isTrue);
    });

    testWidgets('disables Stop while voice-note startup is pending', (
      tester,
    ) async {
      final recorder = _DelayedVoiceNoteRecorder();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _FakeVoiceNoteUploadService(),
          voiceNoteRecorderFactory: () => recorder,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );

      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();

      final stop = tester.widget<IconButton>(
        find.descendant(
          of: find.byKey(const ValueKey('voice-note-recorder-stop')),
          matching: find.byType(IconButton),
        ),
      );
      expect(stop.onPressed, isNull);
      await tester.tap(find.byKey(const ValueKey('voice-note-recorder-stop')));
      expect(recorder.stopCalled, isFalse);

      recorder.startup.complete();
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<IconButton>(
              find.descendant(
                of: find.byKey(const ValueKey('voice-note-recorder-stop')),
                matching: find.byType(IconButton),
              ),
            )
            .onPressed,
        isNotNull,
      );
    });

    testWidgets(
      'permission startup survives transient inactive and resumed states',
      (tester) async {
        final recorder = _DelayedVoiceNoteRecorder();
        final lifecycle = _FakeAppLifecycleNotifier();
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _FakeVoiceNoteUploadService(),
            voiceNoteRecorderFactory: () => recorder,
            appLifecycle: () => lifecycle,
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
          ),
        );
        await _openAttachmentMenu(tester);
        await tester.tap(find.text('Voice note'));
        await tester.pumpAndSettle();

        lifecycle.setLifecycle(AppLifecycleState.inactive);
        lifecycle.setLifecycle(AppLifecycleState.resumed);
        recorder.startup.complete();
        await tester.pumpAndSettle();

        expect(recorder.started, isTrue);
        expect(recorder.cancelled, isFalse);
        expect(
          find.byKey(const ValueKey('voice-note-recorder')),
          findsOneWidget,
        );
      },
    );

    testWidgets('hidden remains a transient lifecycle state', (tester) async {
      final recorder = _FakeVoiceNoteRecorder();
      final lifecycle = _FakeAppLifecycleNotifier();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _FakeVoiceNoteUploadService(),
          voiceNoteRecorderFactory: () => recorder,
          appLifecycle: () => lifecycle,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();

      lifecycle.setLifecycle(AppLifecycleState.hidden);
      await tester.pump();

      expect(recorder.cancelled, isFalse);
      expect(find.byKey(const ValueKey('voice-note-recorder')), findsOneWidget);
    });

    testWidgets(
      'paused cancels startup without waiting for its permission result',
      (tester) async {
        final recorder = _DelayedVoiceNoteRecorder();
        final lifecycle = _FakeAppLifecycleNotifier();
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: _FakeVoiceNoteUploadService(),
            voiceNoteRecorderFactory: () => recorder,
            appLifecycle: () => lifecycle,
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
          ),
        );
        await _openAttachmentMenu(tester);
        await tester.tap(find.text('Voice note'));
        await tester.pumpAndSettle();

        lifecycle.setLifecycle(AppLifecycleState.paused);

        expect(recorder.cancelled, isTrue);
        recorder.startup.complete();
        await tester.pumpAndSettle();
        expect(recorder.started, isFalse);
        expect(recorder.disposed, isTrue);
      },
    );

    for (final lifecycleState in [
      AppLifecycleState.paused,
      AppLifecycleState.detached,
    ]) {
      testWidgets(
        '${lifecycleState.name} starts cancellation without a rendered frame',
        (tester) async {
          final recorder = _FakeVoiceNoteRecorder();
          final lifecycle = _FakeAppLifecycleNotifier();
          await tester.pumpWidget(
            _buildComposeBar(
              uploadService: _FakeVoiceNoteUploadService(),
              voiceNoteRecorderFactory: () => recorder,
              appLifecycle: () => lifecycle,
              onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
            ),
          );
          await _openAttachmentMenu(tester);
          await tester.tap(find.text('Voice note'));
          await tester.pumpAndSettle();

          lifecycle.setLifecycle(lifecycleState);

          expect(recorder.cancelled, isTrue);
          await tester.pumpAndSettle();
          expect(recorder.disposed, isTrue);
          expect(
            find.byKey(const ValueKey('voice-note-recorder')),
            findsNothing,
          );
        },
      );
    }

    testWidgets('voice note rejects an existing attachment like desktop', (
      tester,
    ) async {
      final recorder = _FakeVoiceNoteRecorder();
      final uploadService = _FakeVoiceNoteUploadService()
        ..file = XFile('/tmp/extra.txt');
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          voiceNoteRecorderFactory: () => recorder,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Files'));
      await tester.pumpAndSettle();
      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();

      expect(
        find.text('A voice note must be the only attachment.'),
        findsOneWidget,
      );
      expect(find.text('extra.txt'), findsOneWidget);
      expect(recorder.started, isFalse);
      expect(find.byKey(const ValueKey('voice-note-recorder')), findsNothing);
    });

    testWidgets('voice note stays the only attachment like desktop', (
      tester,
    ) async {
      final recorder = _FakeVoiceNoteRecorder();
      final uploadService = _FakeVoiceNoteUploadService()
        ..file = XFile('/tmp/extra.txt');
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: uploadService,
          voiceNoteRecorderFactory: () => recorder,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('voice-note-recorder-stop')));
      await tester.pumpAndSettle();

      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Files'));
      await tester.pumpAndSettle();

      expect(
        find.text('A voice note must be the only attachment.'),
        findsOneWidget,
      );
      expect(
        find.byKey(
          const ValueKey('voice-note-attachment:/tmp/voice-note-test.m4a'),
        ),
        findsOneWidget,
      );
      expect(find.text('extra.txt'), findsNothing);
    });

    testWidgets(
      'starting a voice note prevents a failed upload from restoring its draft',
      (tester) async {
        final uploadService = _FakeVoiceNoteUploadService()
          ..pendingVoiceNoteUpload = Completer<BlobDescriptor>();
        final recorders = [
          _FakeVoiceNoteRecorder(path: '/tmp/first-voice-note.m4a'),
          _FakeVoiceNoteRecorder(path: '/tmp/second-voice-note.m4a'),
        ];
        await tester.pumpWidget(
          _buildComposeBar(
            uploadService: uploadService,
            voiceNoteRecorderFactory: () => recorders.removeAt(0),
            voiceNotePlayerFactory: _FakeVoiceNotePlayer.new,
            onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
          ),
        );

        await _openAttachmentMenu(tester);
        await tester.tap(find.text('Voice note'));
        await tester.pumpAndSettle();
        await tester.tap(
          find.byKey(const ValueKey('voice-note-recorder-stop')),
        );
        await tester.pumpAndSettle();
        final sendButton = find
            .ancestor(
              of: find.byIcon(BuzzIcons.arrowUp),
              matching: find.byType(IconButton),
            )
            .hitTestable();
        await tester.tap(sendButton);
        await tester.pump();
        expect(
          uploadService.uploadedRecording?.file.path,
          '/tmp/first-voice-note.m4a',
        );

        await _openAttachmentMenu(tester);
        await tester.tap(find.text('Voice note'));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('voice-note-recorder')),
          findsOneWidget,
        );

        uploadService.pendingVoiceNoteUpload!.completeError(
          Exception('upload failed'),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('voice-note-recorder')),
          findsOneWidget,
        );
        expect(
          find.byKey(
            const ValueKey('voice-note-attachment:/tmp/first-voice-note.m4a'),
          ),
          findsNothing,
        );
        await tester.tap(
          find.byKey(const ValueKey('voice-note-recorder-stop')),
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(
            const ValueKey('voice-note-attachment:/tmp/second-voice-note.m4a'),
          ),
          findsOneWidget,
        );
      },
    );

    testWidgets('covering the route cancels its active voice-note recorder', (
      tester,
    ) async {
      final recorder = _FakeVoiceNoteRecorder();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _FakeVoiceNoteUploadService(),
          voiceNoteRecorderFactory: () => recorder,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );
      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();

      final context = tester.element(
        find.byKey(const ValueKey('voice-note-recorder')),
      );
      unawaited(
        Navigator.of(
          context,
        ).push(MaterialPageRoute<void>(builder: (_) => const Scaffold())),
      );
      await tester.pumpAndSettle();

      expect(recorder.cancelled, isTrue);
      expect(find.byKey(const ValueKey('voice-note-recorder')), findsNothing);
    });

    testWidgets('discarding an inline voice note restores the composer', (
      tester,
    ) async {
      final recorder = _FakeVoiceNoteRecorder();
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _FakeVoiceNoteUploadService(),
          voiceNoteRecorderFactory: () => recorder,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );

      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('voice-note-recorder-close')));
      await tester.pump();

      final contentMorph = find.byKey(const ValueKey('composer-content-morph'));
      expect(
        find.descendant(
          of: contentMorph,
          matching: find.byKey(const ValueKey('composer-voice-note-content')),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: contentMorph,
          matching: find.byKey(const ValueKey('composer-standard-content')),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: contentMorph,
          matching: find.byType(SizeTransition),
        ),
        findsWidgets,
      );
      expect(
        find.descendant(
          of: contentMorph,
          matching: find.byType(SlideTransition),
        ),
        findsNothing,
      );
      expect(
        tester.widget<AnimatedSwitcher>(contentMorph).duration,
        const Duration(milliseconds: 140),
      );
      await tester.pumpAndSettle();

      expect(recorder.cancelled, isTrue);
      expect(find.byKey(const ValueKey('voice-note-recorder')), findsNothing);
      expect(find.byTooltip('Add attachment').hitTestable(), findsOneWidget);
      expect(
        find.byKey(const ValueKey('composer-voice-note-remove')),
        findsNothing,
      );
    });

    testWidgets('removing a voice note restores keyboard focus', (
      tester,
    ) async {
      final recorder = _FakeVoiceNoteRecorder();
      final focusNode = FocusNode();
      addTearDown(focusNode.dispose);
      await tester.pumpWidget(
        _buildComposeBar(
          uploadService: _FakeVoiceNoteUploadService(),
          voiceNoteRecorderFactory: () => recorder,
          focusNode: focusNode,
          onSend: (_, _, {mediaTags = const <List<String>>[]}) async {},
        ),
      );

      await _openAttachmentMenu(tester);
      await tester.tap(find.text('Voice note'));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('voice-note-recorder-stop')));
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('composer-voice-note-remove')),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Message'));
      await tester.pump();
      await tester.pump();

      expect(find.byType(TextField), findsOneWidget);
      expect(focusNode.hasFocus, isTrue);
    });
  });

  group('findTrigger', () {
    test('finds @ at start of text', () {
      expect(findTrigger('@alice', 6, '@', stopAtSpace: false), 0);
    });

    test('finds @ after a space', () {
      expect(findTrigger('hello @bob', 10, '@', stopAtSpace: false), 6);
    });

    test('finds @ after a newline', () {
      expect(findTrigger('line1\n@bob', 10, '@', stopAtSpace: false), 6);
    });

    test('returns null when @ is mid-word (no word boundary)', () {
      expect(findTrigger('foo@bar', 7, '@', stopAtSpace: false), isNull);
    });

    test('@ with stopAtSpace:false walks through spaces', () {
      // "@Alice Smith" — cursor at end, should find @ at index 0.
      expect(findTrigger('@Alice Smith', 12, '@', stopAtSpace: false), 0);
    });

    test('@ with stopAtSpace:false walks through spaces after prefix', () {
      expect(findTrigger('hey @Alice Smith', 16, '@', stopAtSpace: false), 4);
    });

    test('finds # at start of text', () {
      expect(findTrigger('#general', 8, '#'), 0);
    });

    test('finds # after a space', () {
      expect(findTrigger('hello #general', 14, '#'), 6);
    });

    test('# with stopAtSpace:true stops at space', () {
      // "hello #chan name" with cursor at end — space stops the walk before #.
      expect(findTrigger('hello #chan name', 15, '#'), isNull);
    });

    test('# stops at newline', () {
      expect(findTrigger('line1\n#foo', 10, '#'), 6);
    });

    test('returns null when # is mid-word', () {
      expect(findTrigger('foo#bar', 7, '#'), isNull);
    });

    test('returns null when cursor is 0', () {
      expect(findTrigger('@hello', 0, '@'), isNull);
    });

    test('returns null on empty text', () {
      expect(findTrigger('', 0, '@'), isNull);
    });

    test('finds trigger right at cursor boundary', () {
      // cursor=1, text="#", should find # at index 0.
      expect(findTrigger('#', 1, '#'), 0);
    });
  });

  group('filterChannels', () {
    final channels = [
      _makeChannel(name: 'general', channelType: 'stream'),
      _makeChannel(name: 'random', channelType: 'stream'),
      _makeChannel(name: 'announcements', channelType: 'forum'),
      _makeChannel(name: 'design-team', channelType: 'stream'),
      _makeChannel(name: 'dm-alice-bob', channelType: 'dm'),
    ];

    test('returns empty list when query is null', () {
      expect(filterChannels(channels, null), isEmpty);
    });

    test('returns all non-DM channels when query is empty string', () {
      final result = filterChannels(channels, '');
      expect(result.length, 4);
      expect(result.every((c) => c.channelType != 'dm'), isTrue);
    });

    test('filters by substring match', () {
      final result = filterChannels(channels, 'gen');
      expect(result.length, 1);
      expect(result.first.name, 'general');
    });

    test('is case-insensitive', () {
      final result = filterChannels(channels, 'RANDOM');
      expect(result.length, 1);
      expect(result.first.name, 'random');
    });

    test('excludes DM channels', () {
      final result = filterChannels(channels, 'dm');
      expect(result, isEmpty);
    });

    test('matches partial channel names', () {
      final result = filterChannels(channels, 'design');
      expect(result.length, 1);
      expect(result.first.name, 'design-team');
    });

    test('limits to 8 results', () {
      final manyChannels = List.generate(
        15,
        (i) => _makeChannel(name: 'channel-$i', channelType: 'stream'),
      );
      final result = filterChannels(manyChannels, '');
      expect(result.length, 8);
    });
  });

  group('spliceAndMoveCursor', () {
    test('replaces text range and moves cursor', () {
      // Simulates "@ali|" with cursor right after the query (no trailing space
      // in the query portion). The replacement includes a trailing space, so
      // the original space before "world" is preserved as-is.
      final controller = TextEditingController(text: 'hello @ali world');
      controller.selection = const TextSelection.collapsed(offset: 10);

      spliceAndMoveCursor(
        controller,
        FocusNode(),
        start: 6,
        replacement: '@Alice ',
      );

      // [start=6, cursor=10) → "hello " + "@Alice " + " world"
      expect(controller.text, 'hello @Alice  world');
      expect(controller.selection.baseOffset, 13); // after "@Alice "
    });

    test('updates text and selection in one editor notification', () {
      final controller = TextEditingController(text: '@ali');
      controller.selection = const TextSelection.collapsed(offset: 4);
      var notifications = 0;
      controller.addListener(() => notifications += 1);

      spliceAndMoveCursor(
        controller,
        FocusNode(),
        start: 0,
        replacement: '@Alice ',
      );

      expect(notifications, 1);
      expect(
        controller.value,
        const TextEditingValue(
          text: '@Alice ',
          selection: TextSelection.collapsed(offset: 7),
        ),
      );
    });

    test('replaces #channel query with channel name', () {
      final controller = TextEditingController(text: 'see #gen for details');
      controller.selection = const TextSelection.collapsed(offset: 8);

      spliceAndMoveCursor(
        controller,
        FocusNode(),
        start: 4,
        replacement: '#general ',
      );

      expect(controller.text, 'see #general  for details');
      expect(controller.selection.baseOffset, 13); // after "#general "
    });

    test('handles replacement at start of text', () {
      final controller = TextEditingController(text: '@bo rest');
      controller.selection = const TextSelection.collapsed(offset: 3);

      spliceAndMoveCursor(
        controller,
        FocusNode(),
        start: 0,
        replacement: '@Bob ',
      );

      expect(controller.text, '@Bob  rest');
      expect(controller.selection.baseOffset, 5);
    });

    test('handles replacement at end of text', () {
      final controller = TextEditingController(text: 'hello #gen');
      controller.selection = const TextSelection.collapsed(offset: 10);

      spliceAndMoveCursor(
        controller,
        FocusNode(),
        start: 6,
        replacement: '#general ',
      );

      expect(controller.text, 'hello #general ');
      expect(controller.selection.baseOffset, 15);
    });

    test('clamps start to text bounds', () {
      final controller = TextEditingController(text: 'hi');
      controller.selection = const TextSelection.collapsed(offset: 2);

      // start beyond text length should be clamped
      spliceAndMoveCursor(
        controller,
        FocusNode(),
        start: 0,
        replacement: '@Name ',
      );

      expect(controller.text, '@Name ');
      expect(controller.selection.baseOffset, 6);
    });
  });
}

MediaUploadService _testUploadService(String nsec) {
  return MediaUploadService(
    baseUrl: 'https://relay.example',
    nsec: nsec,
    pickGalleryImage: () async => null,
    pickGalleryVideo: () async => null,
  );
}

AgentDirectoryEntry _testAgent(String pubkey) {
  return AgentDirectoryEntry(
    pubkey: pubkey,
    displayName: 'Helper Bot',
    respondTo: 'anyone',
    channelIds: const ['shared-channel'],
  );
}

Finder get _collapsedInput =>
    find.byKey(const ValueKey('collapsed-composer-input'));

Future<void> _expandComposer(WidgetTester tester) async {
  if (find.byType(TextField).evaluate().isNotEmpty) return;
  await tester.tap(_collapsedInput);
  await tester.pumpAndSettle();
}

Future<void> _pumpUntilUpload(
  WidgetTester tester,
  bool Function() isReady,
) async {
  final stopwatch = Stopwatch()..start();
  while (!isReady()) {
    if (stopwatch.elapsed >= const Duration(seconds: 5)) {
      fail('Timed out waiting for attachment upload');
    }
    // Let the hash isolate reply on the real event loop before pumping a frame.
    await tester.runAsync(() => Future<void>(() {}));
    await tester.pump();
  }
}

Future<void> _openAttachmentMenu(WidgetTester tester) async {
  await tester.tap(find.byTooltip('Add attachment').hitTestable());
  await tester.pumpAndSettle();
}

Future<void> _openSystemPhotoPicker(WidgetTester tester) async {
  await _openAttachmentMenu(tester);
  await tester.tap(find.text('Photos'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('All photos'));
}

Future<void> _selectAndSendAgentMention(WidgetTester tester) async {
  await _expandComposer(tester);
  await tester.enterText(find.byType(TextField), 'hello @hel');
  await tester.pumpAndSettle();
  await tester.tap(find.text('Helper Bot'));
  await tester.pumpAndSettle();
  await tester.tap(find.byIcon(BuzzIcons.arrowUp));
  await tester.pumpAndSettle();
}

List<({String text, TextStyle style})> _flattenStyledTextSpans(
  InlineSpan root,
) {
  final result = <({String text, TextStyle style})>[];

  void visit(InlineSpan span, TextStyle inheritedStyle) {
    if (span is! TextSpan) return;
    final effectiveStyle = inheritedStyle.merge(span.style);
    if (span.text case final text?) {
      result.add((text: text, style: effectiveStyle));
    }
    for (final child in span.children ?? const <InlineSpan>[]) {
      visit(child, effectiveStyle);
    }
  }

  visit(root, const TextStyle());
  return result;
}

/// Avatar fallback initial rendered for the mention suggestion row titled
/// [labelText] — asserts at the production seam, not the model getter.
String _suggestionAvatarInitial(WidgetTester tester, String labelText) {
  final row = find.ancestor(
    of: find.text(labelText),
    matching: find.byType(ListTile),
  );
  final avatar = find.descendant(of: row, matching: find.byType(AvatarImage));
  final initial = tester.widget<Text>(
    find.descendant(of: avatar, matching: find.byType(Text)),
  );
  return initial.data!;
}

Channel _makeCurrentChannel({
  String channelType = 'stream',
  String visibility = 'open',
  List<String> participantPubkeys = const [],
}) {
  return Channel(
    participantPubkeys: participantPubkeys,
    id: 'channel-1',
    name: 'current',
    channelType: channelType,
    visibility: visibility,
    description: '',
    createdBy: 'pubkey123',
    createdAt: DateTime(2024),
    memberCount: 2,
    isMember: true,
  );
}

Channel _makeSharedMemberChannel() {
  return Channel(
    id: 'shared-channel',
    name: 'shared',
    channelType: 'stream',
    visibility: 'open',
    description: '',
    createdBy: 'pubkey123',
    createdAt: DateTime(2024),
    memberCount: 5,
    isMember: true,
  );
}

Channel _makeChannel({required String name, required String channelType}) {
  return Channel(
    id: 'id-$name',
    name: name,
    channelType: channelType,
    visibility: 'open',
    description: '',
    createdBy: 'pubkey123',
    createdAt: DateTime(2024),
    memberCount: 5,
  );
}

/// Answers the outside-channel mention prompt with Invite.
Future<void> _inviteOutside(WidgetTester tester) async {
  await tester.pumpAndSettle();
  await tester.tap(find.widgetWithText(TextButton, 'Invite'));
}

List<List<Map<dynamic, dynamic>>> _captureNativeComposerMenus() {
  final menus = <List<Map<dynamic, dynamic>>>[];
  TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .setMockMethodCallHandler(SystemChannels.platform, (call) async {
        if (call.method == 'ContextMenu.showSystemContextMenu') {
          menus.add(((call.arguments as Map)['items'] as List).cast<Map>());
        }
        return null;
      });
  addTearDown(
    () => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, null),
  );
  return menus;
}

Future<void> _nativeComposerMenuEvent(
  String method, [
  Object? arguments,
]) async {
  await TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .handlePlatformMessage(
        SystemChannels.platform.name,
        SystemChannels.platform.codec.encodeMethodCall(
          MethodCall(method, arguments),
        ),
        (_) {},
      );
}

Future<void> _tapComposerControl(
  WidgetTester tester,
  String label, {
  int index = 0,
}) async {
  final semanticLabel = label == 'Attachments' ? 'Add attachment' : label;
  final native = find.byWidgetPredicate(
    (widget) =>
        widget is IosGlassNavigationButton &&
        widget.semanticLabel == semanticLabel,
  );
  if (native.evaluate().isNotEmpty) {
    tester.widget<IosGlassNavigationButton>(native.at(index)).onPressed?.call();
  } else {
    await tester.tap(find.byTooltip(semanticLabel).at(index));
  }
}

Future<void> _selectComposerAttachment(
  WidgetTester tester,
  String label,
) async {
  if (find.byKey(const ValueKey('attachment-menu')).evaluate().isEmpty) {
    await _tapComposerControl(tester, 'Attachments');
    await tester.pumpAndSettle();
  }
  await tester.tap(
    find.byKey(ValueKey('attachment-menu-item-${label.toLowerCase()}')),
  );
  await tester.pumpAndSettle();
}

/// A custom-emoji palette that counts how often it is iterated.
class _CountingCustomEmojiList extends ListBase<CustomEmoji> {
  _CountingCustomEmojiList(this._items);

  final List<CustomEmoji> _items;
  var iterations = 0;

  @override
  int get length => _items.length;

  @override
  set length(int value) => throw UnsupportedError('read-only');

  @override
  CustomEmoji operator [](int index) => _items[index];

  @override
  void operator []=(int index, CustomEmoji value) =>
      throw UnsupportedError('read-only');

  @override
  Iterator<CustomEmoji> get iterator {
    iterations += 1;
    return super.iterator;
  }
}

class _ConnectedRelay extends RelaySessionNotifier {
  _ConnectedRelay({this.status = SessionStatus.connected});

  final SessionStatus status;

  @override
  SessionState build() => SessionState(status: status);

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async => const [];

  void setStatus(SessionStatus status) => state = SessionState(status: status);
}

Future<void> _formatAndroidSelection(WidgetTester tester, String style) async {
  tester.state<EditableTextState>(find.byType(EditableText)).showToolbar();
  await tester.pumpAndSettle();
  await tester.tap(find.text('Format'));
  await tester.pumpAndSettle();
  await tester.tap(find.text(style));
  await tester.pumpAndSettle();
}
