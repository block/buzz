import 'package:duo_kit/duo_kit.dart';
import 'package:buzz/shared/widgets/buzz_toast_host.dart';
import 'package:buzz/shared/widgets/duo_toolbar.dart';
import 'package:buzz/shared/widgets/buzz_action_tile.dart';
import 'package:buzz/shared/widgets/ios_glass_navigation_button.dart';
import 'package:buzz/features/activity/activity_page.dart';
import 'package:buzz/features/activity/activity_provider.dart';
import 'package:buzz/features/activity/feed_item.dart';
import 'package:buzz/features/activity/inbox_item.dart';
import 'package:buzz/features/channels/channels_page.dart';
import 'package:buzz/features/home/home_page.dart';
import 'package:buzz/shared/drafts/compose_drafts_provider.dart';
import 'package:buzz/shared/widgets/ios_navigation_bar.dart';
import 'package:buzz/shared/widgets/adaptive_conversation_pane.dart';
import 'package:buzz/features/forum/forum_posts_view.dart';
import 'package:buzz/features/channels/me/me_assistant_picker_sheet.dart';
import 'package:buzz/features/channels/me/me_chat_settings.dart';
import 'package:buzz/shared/widgets/dm_header_portrait.dart';
import 'package:buzz/features/channels/dm_voice_agent_provider.dart';
import 'package:buzz/shared/relay/relay_author_provider.dart';
import 'package:buzz/shared/community/community.dart';
import 'package:buzz/features/channels/add_members_sheet.dart';
import 'package:buzz/features/channels/default_agent_launcher.dart';
import 'package:buzz/features/channels/bestie_welcome.dart';
import 'package:buzz/features/channels/bestie_welcome_storage.dart';
import 'package:buzz/shared/me/default_agent.dart';
import 'package:buzz/features/channels/compose_bar.dart';
import 'package:buzz/features/channels/solo_follow_ups.dart';
import 'package:buzz/features/channels/solo_queue_store.dart';
import 'package:buzz/features/channels/send_message_provider.dart';
import 'package:buzz/features/channels/agent_reply_handoff.dart';
import 'package:buzz/features/channels/me/me_messages_provider.dart';
import 'package:buzz/shared/me/me_assistants.dart';
import 'package:buzz/shared/me/me_sync.dart';
import 'package:buzz/features/channels/me/me_page.dart';
import 'package:buzz/shared/me/me_groups.dart';
import 'package:flutter/semantics.dart';
import 'package:buzz/features/channels/message_media_avatar.dart';
import 'package:buzz/features/channels/saved_channel_page.dart';

import 'dart:async';

import 'package:buzz/shared/push/push_bridge.dart';
import 'package:buzz/features/channels/channel_actions_sheet.dart';

import '../profile/presence_snapshot_test.dart'
    show PresenceTestRelay, presenceEvent;

import 'dart:collection';
import 'dart:convert';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/gestures.dart' show PointerScrollEvent;
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart'
    show
        MatrixUtils,
        RenderParagraph,
        RenderRepaintBoundary,
        ScrollDirection,
        SemanticsAction,
        SemanticsNode;
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:hooks_riverpod/misc.dart' show Override;
import 'package:http/http.dart' as http;
import 'package:http/testing.dart' as http_testing;
import 'package:buzz/shared/theme/buzz_icons.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:pointycastle/digests/sha256.dart';
import 'package:scrollable_positioned_list/scrollable_positioned_list.dart';
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_detail_page.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/channel_messages_provider.dart';
import 'package:buzz/features/channels/channel_window.dart';
import 'package:buzz/features/channels/channel_mutes/channel_mutes_provider.dart';
import 'package:buzz/features/channels/channel_mutes/channel_mutes_storage.dart';
import 'package:buzz/features/channels/channel_stars/channel_stars_provider.dart';
import 'package:buzz/features/channels/channel_stars/channel_stars_storage.dart';
import 'package:buzz/features/channels/channel_typing_provider.dart';
import 'package:buzz/features/channels/composer_dock_size_reporter.dart';
import 'package:buzz/features/channels/date_formatters.dart';
import 'package:buzz/features/channels/day_divider.dart';
import 'package:buzz/shared/emoji/emoji_picker.dart';
import 'package:buzz/features/channels/huddle_agents_provider.dart';
import 'package:buzz/features/channels/ime_metrics_settle_observer.dart';
import 'package:buzz/features/channels/local_message_send_animation_provider.dart';
import 'package:buzz/features/channels/local_send_bubble_surface.dart';
import 'package:buzz/features/channels/message_action_backdrop_state.dart';
import 'package:buzz/features/channels/message_author_visibility.dart';
import 'package:buzz/features/channels/message_content.dart';
import 'package:buzz/features/channels/message_content/edited_marker.dart';
import 'package:buzz/shared/widgets/message_attachment_corners.dart';
import 'package:buzz/features/channels/mobile_huddle_controller.dart';
import 'package:buzz/features/channels/reaction_row.dart';
import 'package:buzz/features/channels/mentions/mention_candidates_provider.dart';
import 'package:buzz/features/channels/message_mention_pill.dart';
import 'package:buzz/shared/utils/string_utils.dart';
import 'package:buzz/shared/channels/saved_message_store.dart';
import 'package:buzz/shared/crypto/event_signing.dart';
import 'package:buzz/shared/profile/profile_event_parser.dart';
import 'package:buzz/shared/profile/profile_snapshot.dart';
import 'package:buzz/features/channels/thread_detail_page.dart';
import 'package:buzz/features/channels/thread_replies_provider.dart';
import 'package:buzz/features/channels/timeline_message.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/activity/inbox_local_state_provider.dart';
import 'package:buzz/shared/read_state/read_state_format.dart';
import 'package:buzz/shared/read_state/read_state_provider.dart';
import 'package:buzz/shared/read_state/message_read_state.dart';
import 'package:buzz/features/channels/unread_badge/observed_unread_event.dart';
import 'package:buzz/features/channels/small_avatar.dart';
import 'package:buzz/features/profile/profile_provider.dart';
import 'package:buzz/features/profile/presence_cache_provider.dart';
import 'package:buzz/shared/agents/owned_agent_directory.dart';
import 'package:buzz/shared/profile/user_cache_provider.dart';
import 'package:buzz/shared/profile/user_profile.dart';
import 'package:buzz/shared/profile/verified_profile_owner.dart';
import 'package:buzz/features/profile/user_profile_sheet.dart';
import 'package:buzz/shared/identity_archives/identity_archives.dart';
import 'package:buzz/shared/identity_names/identity_names.dart';
import 'package:buzz/shared/community/community_provider.dart';
import 'package:buzz/shared/emoji/emoji_burst.dart';
import 'package:buzz/shared/mentions/agent_identity_provider.dart';
import 'package:buzz/shared/huddle/huddle.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/widgets/avatar_shape.dart';
import 'package:buzz/shared/widgets/app_list_card.dart';
import 'package:buzz/shared/widgets/avatar_image.dart';
import 'package:buzz/shared/widgets/frosted_app_bar.dart';
import 'package:buzz/shared/widgets/frosted_scaffold.dart';
import 'package:buzz/shared/widgets/flapping_bee.dart';
import 'package:buzz/shared/widgets/keyboard_dismiss_on_drag.dart';
import 'package:buzz/shared/widgets/app_list.dart';
import 'package:buzz/shared/widgets/skeleton.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../../helpers/message_link_finders.dart';
import '../../helpers/thread_ids.dart';
import '../../helpers/widget_helpers.dart';

part 'thread_reply_refresh_cases.dart';
part 'channel_detail_page_test/edit_authorization_tests.dart';
part 'thread_title_capsule_cases.dart';
part 'channel_detail_page_test/loading_review_tests.dart';
part 'channel_detail_page_test/presence_tests.dart';
part 'channel_detail_page_test/action_row_tests.dart';
part 'channel_detail_page_test/bubble_tests.dart';
part 'channel_detail_page_test/message_width_tests.dart';
part 'channel_detail_page_test/author_visibility_tests.dart';
part 'channel_detail_page_test/swipe_reply_tests.dart';
part 'channel_detail_page_test/review_avatar_tests.dart';
part 'channel_detail_page_test/archive_navigation_tests.dart';
part 'channel_detail_page_test/saved_channel_preview_tests.dart';

const _channelId = '11111111-2222-4333-8444-555555555555';
const _huddleChannelId = '8d764100-fd8f-44cf-9c98-6d8fbd739b8c';
const _otherChannelId = '22222222-3333-4444-8555-666666666666';
const _otherHuddleChannelId = '9e875211-ae90-45df-8da9-7e9ace84ca9d';

final _mutableHuddleMembersProvider =
    NotifierProvider<_MutableHuddleMembersNotifier, List<ChannelMember>>(
      () => _MutableHuddleMembersNotifier(const []),
    );

/// Shared mock prefs for providers that read [savedPrefsProvider]
/// (e.g. the compose bar's draft store). Initialized in [main].
late SharedPreferences _testPrefs;

final _testChannel = Channel(
  id: _channelId,
  name: 'general',
  channelType: 'stream',
  visibility: 'open',
  description: 'General discussion',
  createdBy: 'abc123',
  createdAt: DateTime(2025),
  memberCount: 5,
  isMember: true,
);

NostrEvent _textMsg({
  required String id,
  required String pubkey,
  required String content,
  int createdAt = 1000,
  List<List<String>> extraTags = const [],
}) => NostrEvent(
  id: id,
  pubkey: pubkey,
  createdAt: createdAt,
  kind: EventKind.streamMessage,
  tags: [
    ['h', _channelId],
    ...extraTags,
  ],
  content: content,
  sig: '',
);

NostrEvent _systemMsg({
  required String id,
  required Map<String, dynamic> payload,
  int createdAt = 1000,
}) => NostrEvent(
  id: id,
  pubkey: 'relay',
  createdAt: createdAt,
  kind: EventKind.systemMessage,
  tags: [
    ['h', _channelId],
  ],
  content: jsonEncode(payload),
  sig: '',
);

NostrEvent _huddleMsg({
  required String id,
  required int kind,
  String pubkey = 'alice',
  int createdAt = 1000,
  String ephemeralChannelId = _huddleChannelId,
}) => NostrEvent(
  id: id,
  pubkey: pubkey,
  createdAt: createdAt,
  kind: kind,
  tags: [
    ['h', _channelId],
  ],
  content: jsonEncode({'ephemeral_channel_id': ephemeralChannelId}),
  sig: '',
);

NostrEvent _reaction({
  required String id,
  required String targetId,
  String pubkey = 'bob',
  int createdAt = 2000,
  String content = '👍',
}) => NostrEvent(
  id: id,
  pubkey: pubkey,
  createdAt: createdAt,
  kind: EventKind.reaction,
  tags: [
    ['h', _channelId],
    ['e', targetId],
  ],
  content: content,
  sig: '',
);

NostrEvent _deletion({
  required String id,
  required List<String> targetIds,
  int createdAt = 2000,
}) => NostrEvent(
  id: id,
  pubkey: 'abc123',
  createdAt: createdAt,
  kind: EventKind.deletion,
  tags: [
    ['h', _channelId],
    for (final t in targetIds) ['e', t],
  ],
  content: '',
  sig: '',
);

NostrEvent _edit({
  required String id,
  required String targetId,
  required String content,
  int createdAt = 2000,
  String pubkey = 'alice',
}) => NostrEvent(
  id: id,
  pubkey: pubkey,
  createdAt: createdAt,
  kind: EventKind.streamMessageEdit,
  tags: [
    ['h', _channelId],
    ['e', targetId],
  ],
  content: content,
  sig: '',
);

Widget _buildTestable({
  /// Wraps the navigator in [BuzzToastHost], as the app does.
  bool toastHost = false,
  List<AgentDirectoryEntry> soloAgents = const [],
  String? bestie,
  bool useRealChannelProviders = false,
  bool useRealEditProviders = false,
  ProfileNotifier? profileNotifier,
  String? signingPubkey,
  bool darkTheme = false,
  String? chatColor,
  bool personalChat = false,
  required List<NostrEvent> messages,
  List<NostrEvent> huddleMessages = const [],
  Map<String, ChannelWindowThreadSummary> huddleSummaries = const {},
  PresenceCacheNotifier? presenceCache,
  List<OwnedAgentDirectoryEntry>? ownedAgents,
  List<TypingEntry> typing = const [],
  Map<String, UserProfile> users = const {},
  Set<String>? knownAgentPubkeys,
  Set<String> inventoryAgents = const {},
  Set<String> voiceAgents = const {},
  Future<Set<String>> Function()? loadChannelBotPubkeys,
  bool watchChannelMembershipUpdates = false,
  Future<List<AgentDirectoryEntry>> Function()? loadAgentDirectory,
  Future<Map<String, String>> Function()? loadAgentOwners,
  UserCacheNotifier? userCacheNotifier,
  List<ChannelMember> members = const [],
  Set<String>? archived,
  List<ChannelMember> huddleMembers = const [],
  _MutableHuddleMembersNotifier? huddleMembersNotifier,
  Set<String>? huddleRecordAgentPubkeys,
  Set<String> Function()? readHuddleRecordAgentPubkeys,
  Channel? channel,
  ChannelDetails Function()? channelDetails,
  List<Channel>? channels,
  _FakeChannelsNotifier? channelsNotifier,
  List<NavigatorObserver> navigatorObservers = const [],
  Future<List<ChannelMember>> Function()? loadMembers,
  List<UserProfile>? directoryPeople,
  ChannelActions Function(Ref ref)? createChannelActions,
  ReadStateNotifier? readStateNotifier,
  InboxLocalStateNotifier? inboxLocalState,
  _FakeMessagesNotifier? messagesNotifier,
  Future<SavedChannelPreview?>? savedPreview,
  Future<List<NostrEvent>?>? savedThreadPreview,

  /// The channel's own history in a personal chat, which [messagesNotifier]
  /// does not back there.
  _FakeMessagesNotifier? channelMessagesNotifier,
  _FakeTypingNotifier? typingNotifier,
  _FakeTypingNotifier? huddleTypingNotifier,
  String? canvasContent,
  List<Override> extraOverrides = const [],
  String? initialMessageId,
  NostrEvent? initialMessage,
  String? initialThreadRootId,
  InitialThreadRouteBehavior initialThreadRouteBehavior =
      InitialThreadRouteBehavior.push,
  Map<String, List<NostrEvent>> threadReplies = const {},
  Map<String, Future<List<NostrEvent>>> pendingThreadReplies = const {},
  Map<String, Future<List<NostrEvent>> Function()> threadReplyLoaders =
      const {},
  Map<String, List<NostrEvent>> localThreadReplies = const {},
  TextScaler textScaler = TextScaler.noScaling,
  bool disableAnimations = false,
  ValueNotifier<FoldStrip?>? huddleStrip,
  bool disableRetries = false,
  Duration? Function(int retryCount, Object error)? providerRetry,
  RelaySessionNotifier? relaySessionNotifier,
  RelayConfigNotifier? relayConfigNotifier,
  HuddleMediaFactory? huddleMediaFactory,
  HuddleTransportFactory? huddleTransportFactory,
  HuddleHumanCountLoader? huddleHumanCountLoader,
  List<NostrEvent> huddleLifecycle = const [],
  bool? huddleHistoryMembership,
  String? huddleCurrentPubkey,
  String? huddleRelayAuthor,
  Future<String?> Function(String relayUrl)? loadRelayAuthor,
  http.Client? mediaClient,
  Widget? home,
  Stream<MeGroups>? organization,
  SendMessage? sender,
  SendMessage? soloSender,
  ChannelRoutePlacement placement = ChannelRoutePlacement.ordinary,
}) {
  final resolvedChannel = channel ?? _testChannel;
  final navigatorKey = GlobalKey<NavigatorState>();
  final fakeChannelsNotifier =
      channelsNotifier ?? _FakeChannelsNotifier(channels ?? [resolvedChannel]);
  final fakeMessagesNotifier =
      messagesNotifier ?? _FakeMessagesNotifier(messages);
  return ProviderScope(
    retry: providerRetry ?? (disableRetries ? (_, _) => null : null),
    overrides: [
      ownedCodexVoiceAgentsProvider.overrideWith((ref) async => voiceAgents),
      if (archived != null)
        identityArchivesProvider.overrideWith((ref) async => archived),
      if (bestie != null)
        defaultAgentProvider.overrideWith((ref) => Stream.value(bestie)),
      if (sender != null) sendMessageProvider.overrideWithValue(sender),
      if (soloSender != null) ...[
        meSendMessageProvider.overrideWithValue(soloSender),
        meAssistantOwnershipProvider('agent').overrideWith((ref) async => true),
      ],
      meGroupsProvider.overrideWith(
        (ref) =>
            organization ??
            Stream.value(
              MeGroups(channels: personalChat ? [resolvedChannel.id] : []),
            ),
      ),
      if (personalChat) ...[
        meSyncProvider.overrideWithValue(
          MeSync(
            RelaySessionNotifier(),
            RelayConfig(
              baseUrl: 'https://relay.test',
              nsec: nostr.Nip19.encode(
                prefix: nostr.Nip19Prefix.nsec,
                data:
                    '0000000000000000000000000000000000000000000000000000000000000001',
              ),
            ),
          ),
        ),
        meMessagesProvider(_channelId).overrideWith(() => fakeMessagesNotifier),
        meAssistantsProvider.overrideWith((ref) async => soloAgents),
      ],
      if (!useRealEditProviders)
        channelMessagesProvider(_channelId).overrideWith(
          () => personalChat
              ? channelMessagesNotifier ?? _FakeMessagesNotifier(messages)
              : fakeMessagesNotifier,
        ),
      if (savedPreview != null)
        savedChannelPreviewProvider(
          _channelId,
        ).overrideWith((ref) => savedPreview),
      if (savedThreadPreview != null)
        savedThreadPreviewProvider.overrideWith((ref, _) => savedThreadPreview),
      channelMessagesProvider(_huddleChannelId).overrideWith(
        () => _FakeMessagesNotifier(
          huddleMessages,
          channelId: _huddleChannelId,
          summaries: huddleSummaries,
        ),
      ),
      channelTypingProvider(
        _channelId,
      ).overrideWith(() => typingNotifier ?? _FakeTypingNotifier(typing)),
      channelTypingProvider(_huddleChannelId).overrideWith(
        () =>
            huddleTypingNotifier ??
            _FakeTypingNotifier(const [], channelId: _huddleChannelId),
      ),
      userCacheProvider.overrideWith(
        () => userCacheNotifier ?? _FakeUserCacheNotifier(users),
      ),
      profileProvider.overrideWith(
        () => profileNotifier ?? _FakeProfileNotifier(),
      ),
      if (signingPubkey != null)
        myPubkeyProvider.overrideWithValue(signingPubkey),
      if (ownedAgents != null)
        ownedAgentDirectoryProvider.overrideWith((ref) async => ownedAgents),
      if (presenceCache != null)
        presenceCacheProvider.overrideWith(() => presenceCache),
      if (!useRealChannelProviders)
        channelsProvider.overrideWith(() => fakeChannelsNotifier),
      channelStarsProvider.overrideWith(_FakeChannelStarsNotifier.new),
      channelPinsProvider.overrideWith(_FakeChannelStarsNotifier.new),
      channelMutesProvider.overrideWith(_FakeChannelMutesNotifier.new),
      if (!useRealChannelProviders)
        channelDetailsProvider(_channelId).overrideWith(
          (ref) async =>
              channelDetails?.call() ??
              ChannelDetails.fromChannel(resolvedChannel),
        ),
      channelCanvasProvider(_channelId).overrideWith(
        (ref) async => ChannelCanvas(
          content: canvasContent,
          updatedAt: null,
          authorPubkey: null,
        ),
      ),
      if (!watchChannelMembershipUpdates)
        channelMembersProvider(_channelId).overrideWith(
          (ref) async => loadMembers != null ? loadMembers() : members,
        ),
      channelMembersProvider(_huddleChannelId).overrideWith(
        (ref) async => huddleMembersNotifier == null
            ? huddleMembers
            : ref.watch(_mutableHuddleMembersProvider),
      ),
      if (huddleMembersNotifier != null)
        _mutableHuddleMembersProvider.overrideWith(() => huddleMembersNotifier),
      if (huddleRecordAgentPubkeys != null ||
          readHuddleRecordAgentPubkeys != null)
        huddleManagedAgentRecordPubkeysProvider(_huddleChannelId).overrideWith(
          (ref) async => (
            scope: ref.watch(huddleManagedAgentRecordScopeProvider),
            agents:
                readHuddleRecordAgentPubkeys?.call() ??
                huddleRecordAgentPubkeys!,
          ),
        ),
      if (!watchChannelMembershipUpdates)
        channelBotPubkeysProvider(_channelId).overrideWith(
          (ref) async => loadChannelBotPubkeys?.call() ?? const <String>{},
        ),
      channelBotPubkeysProvider(_huddleChannelId).overrideWith(
        (ref) async => {
          for (final member in huddleMembers)
            if (member.isBot) member.pubkey.toLowerCase(),
        },
      ),
      if (!useRealEditProviders)
        agentOwnersProvider.overrideWith(
          (ref) async => loadAgentOwners?.call() ?? const <String, String>{},
        ),
      if (!useRealEditProviders)
        agentDirectoryProvider.overrideWith(
          (ref) async => loadAgentDirectory?.call() ?? const [],
        ),
      if (knownAgentPubkeys != null)
        knownAgentPubkeysProvider.overrideWithValue(knownAgentPubkeys),
      meAgentInventoryReadProvider.overrideWithValue(
        () async => {...inventoryAgents},
      ),
      if (directoryPeople != null)
        mentionUserSearchProvider.overrideWith(
          (ref, query) async => [
            for (final person in directoryPeople)
              if (person.displayName!.toLowerCase().contains(
                query.trim().toLowerCase(),
              ))
                person,
          ],
        ),
      if (createChannelActions != null)
        channelActionsProvider.overrideWith(createChannelActions),
      if (readStateNotifier != null)
        readStateProvider.overrideWith(() => readStateNotifier),
      if (inboxLocalState != null)
        inboxLocalStateProvider.overrideWith(() => inboxLocalState),
      for (final entry in threadReplies.entries)
        threadRepliesProvider(
          ThreadRepliesArgs(channelId: _channelId, rootId: entry.key),
        ).overrideWith((ref) async => entry.value),
      for (final entry in pendingThreadReplies.entries)
        threadRepliesProvider(
          ThreadRepliesArgs(channelId: _channelId, rootId: entry.key),
        ).overrideWith((ref) => entry.value),
      for (final entry in threadReplyLoaders.entries)
        threadRepliesProvider(
          ThreadRepliesArgs(channelId: _channelId, rootId: entry.key),
        ).overrideWith((ref) => entry.value()),
      for (final entry in localThreadReplies.entries)
        threadLocalRepliesProvider(
          ThreadRepliesArgs(channelId: _channelId, rootId: entry.key),
        ).overrideWith(
          () => _FakeThreadLocalRepliesNotifier(
            ThreadRepliesArgs(channelId: _channelId, rootId: entry.key),
            entry.value,
          ),
        ),
      // Keep profile parsing real, but off the isolate fake async can't run.
      profileEventBatchParserProvider.overrideWithValue(
        (events) async => events.map(parseProfileEvent).toList(),
      ),
      // Stub the relay client provider so preloadMembers doesn't crash.
      relayClientProvider.overrideWithValue(
        RelayClient(baseUrl: 'http://localhost:3000'),
      ),
      if (mediaClient != null) ...[
        mediaGetAuthServiceProvider.overrideWithValue(
          MediaGetAuthService(baseUrl: 'https://relay.example', nsec: null),
        ),
        mediaHttpClientProvider.overrideWithValue(mediaClient),
      ],
      if (relaySessionNotifier != null ||
          (resolvedChannel.isDm &&
              resolvedChannel.participantPubkeys.toSet().length == 2))
        relaySessionProvider.overrideWith(
          () => relaySessionNotifier ?? _IdentityUpdateRelaySession(),
        ),
      if (relayConfigNotifier != null)
        relayConfigProvider.overrideWith(() => relayConfigNotifier),
      if (huddleMediaFactory != null)
        huddleMediaFactoryProvider.overrideWithValue(huddleMediaFactory),
      if (huddleTransportFactory != null)
        huddleTransportFactoryProvider.overrideWithValue(
          huddleTransportFactory,
        ),
      if (huddleHumanCountLoader != null)
        huddleHumanCountProvider.overrideWithValue(huddleHumanCountLoader),
      relayAuthorProvider.overrideWith(
        (ref, url) async =>
            loadRelayAuthor == null ? huddleRelayAuthor : loadRelayAuthor(url),
      ),
      huddleLifecycleProvider(
        _channelId,
      ).overrideWith((ref) => Stream.value(huddleLifecycle)),
      if (huddleHistoryMembership != null)
        huddleHistoryMembershipProvider(
          _huddleChannelId,
        ).overrideWithValue(huddleHistoryMembership),
      if (huddleCurrentPubkey != null)
        currentPubkeyProvider.overrideWith((ref) => huddleCurrentPubkey),
      appLifecycleProvider.overrideWith(_TestAppLifecycleNotifier.new),
      // Compose bar drafts persist through SharedPreferences.
      savedPrefsProvider.overrideWithValue(_testPrefs),
      ...extraOverrides,
    ],
    child: MaterialApp(
      debugShowCheckedModeBanner: false,
      navigatorKey: navigatorKey,
      theme: chatColor != null
          ? mobileAppearanceTheme(
              darkTheme ? Brightness.dark : Brightness.light,
              chatColor,
            )
          : darkTheme
          ? AppTheme.dark()
          : AppTheme.light(),
      builder: (context, child) {
        final page = MediaQuery(
          data: MediaQuery.of(context).copyWith(
            textScaler: textScaler,
            disableAnimations: disableAnimations,
          ),
          child: huddleStrip == null
              ? MobileHuddleShell(navigatorKey: navigatorKey, child: child!)
              : ValueListenableBuilder<FoldStrip?>(
                  valueListenable: huddleStrip,
                  builder: (context, strip, _) => DuoToolbarScope(
                    strip: strip,
                    active: true,
                    child: MobileHuddleShell(
                      navigatorKey: navigatorKey,
                      child: child!,
                    ),
                  ),
                ),
        );
        return toastHost ? BuzzToastHost(child: page) : page;
      },
      navigatorObservers: navigatorObservers,
      home:
          home ??
          ChannelDetailPage(
            channel: resolvedChannel,
            personalChat: personalChat,
            placement: placement,
            initialMessageId: initialMessageId,
            initialMessage: initialMessage,
            initialThreadRootId: initialThreadRootId,
            initialThreadRouteBehavior: initialThreadRouteBehavior,
          ),
    ),
  );
}

Widget _buildNavigationTestable({
  required Channel channelA,
  required Channel channelB,
  required RelaySessionNotifier relaySession,
}) {
  return ProviderScope(
    overrides: [
      relaySessionProvider.overrideWith(() => relaySession),
      channelMessagesProvider(
        channelA.id,
      ).overrideWith(() => _FakeMessagesNotifier([], channelId: channelA.id)),
      channelMessagesProvider(
        channelB.id,
      ).overrideWith(() => _FakeMessagesNotifier([], channelId: channelB.id)),
      channelTypingProvider(
        channelA.id,
      ).overrideWith(() => _FakeTypingNotifier([], channelId: channelA.id)),
      channelTypingProvider(
        channelB.id,
      ).overrideWith(() => _FakeTypingNotifier([], channelId: channelB.id)),
      channelDetailsProvider(
        channelA.id,
      ).overrideWith((ref) async => ChannelDetails.fromChannel(channelA)),
      channelDetailsProvider(
        channelB.id,
      ).overrideWith((ref) async => ChannelDetails.fromChannel(channelB)),
      channelMembersProvider(
        channelA.id,
      ).overrideWith((ref) async => const <ChannelMember>[]),
      channelMembersProvider(
        channelB.id,
      ).overrideWith((ref) async => const <ChannelMember>[]),
      userCacheProvider.overrideWith(() => _FakeUserCacheNotifier({})),
      profileProvider.overrideWith(() => _FakeProfileNotifier()),
      channelsProvider.overrideWith(
        () => _FakeChannelsNotifier([channelA, channelB]),
      ),
      relayClientProvider.overrideWithValue(
        RelayClient(baseUrl: 'http://localhost:3000'),
      ),
      savedPrefsProvider.overrideWithValue(_testPrefs),
    ],
    child: MaterialApp(
      theme: AppTheme.light(),
      home: ChannelDetailPage(channel: channelA),
    ),
  );
}

/// Finder that searches for text within RichText spans. [find.text] only
/// matches the top-level text property; this also searches nested TextSpans.
Finder findRichText(String text) {
  return find.byWidgetPredicate((widget) {
    if (widget is RichText) {
      return widget.text.toPlainText().contains(text);
    }
    return false;
  }, description: 'RichText containing "$text"');
}

double? effectiveFontSizeForText(
  InlineSpan span,
  String text, [
  TextStyle? inheritedStyle,
]) {
  if (span is! TextSpan) return null;
  final effectiveStyle = inheritedStyle?.merge(span.style) ?? span.style;
  if ((span.text ?? '').contains(text)) return effectiveStyle?.fontSize;
  for (final child in span.children ?? const <InlineSpan>[]) {
    final size = effectiveFontSizeForText(child, text, effectiveStyle);
    if (size != null) return size;
  }
  return null;
}

const _directoryAlice =
    'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
const _directoryBob =
    'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
Future<void> _scrollDetailsTo(WidgetTester tester, Finder target) async {
  final list = find.byKey(const ValueKey('channel-details-page-list'));
  await tester.scrollUntilVisible(
    target,
    220,
    scrollable: find
        .descendant(of: list, matching: find.byType(Scrollable))
        .first,
  );
  await Scrollable.ensureVisible(tester.element(target), alignment: 0.5);
  await tester.pumpAndSettle();
}

void main() {
  _savedChannelPreviewTests();
  testWidgets('chat Back follows visibility of the conversation list', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(951, 669);
    tester.view.viewPadding = const FakeViewPadding(right: 76);
    tester.view.padding = const FakeViewPadding(right: 76);
    addTearDown(tester.view.reset);
    final controller = ConversationPaneController()
      ..open(
        'chat',
        (_) => ChannelDetailPage(channel: _testChannel),
        animate: false,
      );
    addTearDown(controller.dispose);
    await tester.pumpWidget(
      _buildTestable(
        messages: const [],
        home: AdaptiveConversationDestination(
          controller: controller,
          child: const Text('Conversation list'),
        ),
      ),
    );
    await tester.pumpAndSettle();
    FrostedAppBar header() =>
        tester.widget<FrostedAppBar>(find.byType(FrostedAppBar));
    expect(find.text('Conversation list'), findsOneWidget);
    expect(header().automaticallyImplyLeading, isFalse);
    expect(header().nativeLargeTitle, isFalse);
    final openNav = find.byWidgetPredicate(
      (w) => w is IosNavigationBar && !w.standaloneControl,
    );
    expect(tester.getRect(openNav).right, 951);
    expect(
      tester.getRect(openNav).left,
      tester.getRect(find.byType(FrostedScaffold)).left,
    );
    expect(
      tester.widget<IosNavigationBar>(openNav).titleInsets,
      const EdgeInsets.only(right: 76),
    );
    for (final left in [false, true]) {
      tester.view.physicalSize = const Size(466, 678);
      tester.view.viewPadding = FakeViewPadding(
        left: left ? 76 : 0,
        right: left ? 0 : 76,
      );
      tester.view.padding = tester.view.viewPadding;
      await tester.pumpAndSettle();
      expect(header().nativeLargeTitle, isFalse);
      expect(header().automaticallyImplyLeading, isTrue);
      final nav = find.byWidgetPredicate(
        (w) => w is IosNavigationBar && !w.standaloneControl,
      );
      expect(tester.getRect(nav).left, 0);
      expect(tester.getRect(nav).right, 466);
      expect(tester.widget<IosNavigationBar>(nav).centerTitleInPane, isTrue);
      expect(
        tester.widget<IosNavigationBar>(nav).titleInsets,
        EdgeInsets.only(left: left ? 76 : 0, right: left ? 0 : 76),
      );
    }
    tester.view.physicalSize = const Size(390, 800);
    tester.view.viewPadding = const FakeViewPadding(bottom: 34);
    tester.view.padding = const FakeViewPadding(bottom: 34);
    await tester.pumpAndSettle();
    expect(find.text('Conversation list'), findsNothing);
    expect(header().automaticallyImplyLeading, isTrue);
    expect(header().nativeLargeTitle, isFalse);
    tester.view.physicalSize = const Size(951, 669);
    await tester.pumpAndSettle();
    expect(header().automaticallyImplyLeading, isFalse);
    // A linked channel pushed over the pane root must keep a visible Back.
    final detailNavigator = Navigator.of(
      tester.element(find.byType(ChannelDetailPage)),
    );
    unawaited(
      detailNavigator.push(
        MaterialPageRoute<void>(
          builder: (_) => ChannelDetailPage(channel: _testChannel),
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(header().automaticallyImplyLeading, isTrue);
    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    expect(header().automaticallyImplyLeading, isFalse);
    final head = formatTimeline([
      _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      ),
    ]).first;
    unawaited(
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: head,
            allMessages: [head],
            channelId: _channelId,
            currentPubkey: null,
            isMember: true,
            isArchived: false,
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(find.byType(ThreadDetailPage), findsOneWidget);
    expect(header().automaticallyImplyLeading, isTrue);
    expect(
      Navigator.of(tester.element(find.byType(ThreadDetailPage))).canPop(),
      isTrue,
    );
    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    expect(header().automaticallyImplyLeading, isFalse);
    tester.view.physicalSize = const Size(466, 678);
    tester.view.viewPadding = const FakeViewPadding(right: 76);
    tester.view.padding = tester.view.viewPadding;
    await tester.pumpWidget(_buildTestable(messages: const []));
    await tester.pumpAndSettle();
    expect(header().automaticallyImplyLeading, isTrue);
    expect(header().nativeTitleInsets, const EdgeInsets.only(right: 76));
    expect(
      tester.getRect(find.byType(ComposeBar)).right,
      lessThanOrEqualTo(390),
    );
  }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));
  testWidgets('Solo and channel headers show bounded roster portraits', (
    tester,
  ) async {
    for (final personalChat in [true, false]) {
      for (final count in [1, 3, 7]) {
        final members = [
          for (var i = 0; i < count; i++)
            ChannelMember(
              pubkey: i == 0 ? 'self' : 'agent-$i',
              role: i == 0 ? 'owner' : 'bot',
              joinedAt: DateTime(2025),
            ),
        ];
        await tester.pumpWidget(
          _buildTestable(
            personalChat: personalChat,
            messages: const [],
            members: members,
            users: {
              for (final member in members)
                member.pubkey: UserProfile(
                  pubkey: member.pubkey,
                  displayName: member.pubkey,
                ),
            },
          ),
        );
        await tester.pumpAndSettle();
        final header = find.byKey(const ValueKey('dm-header-avatar'));
        expect(header, findsOneWidget);
        final portraits = tester
            .widgetList<DmHeaderPortrait>(
              find.descendant(
                of: header,
                matching: find.byType(DmHeaderPortrait),
              ),
            )
            .toList();
        expect(
          portraits.length,
          personalChat
              ? (count == 1 ? 1 : (count - 1).clamp(0, 4))
              : count.clamp(0, 4),
        );
        expect(
          portraits.every((portrait) => portrait.isAgent),
          personalChat && count != 1,
        );
        expect(
          find.byKey(const ValueKey('channel-header-member-count')),
          findsNothing,
        );
        expect(
          find.byKey(const ValueKey('channel-header-name')),
          findsOneWidget,
        );
        await tester.pumpWidget(const SizedBox());
      }
    }

    // Opening a Solo chat refetches its roster. While that fetch is in
    // flight, the header draws the roster it already knows instead of the
    // viewer alone, so the agent portrait doesn't flash away and back.
    final listed = [
      ChannelMember(pubkey: 'self', role: 'owner', joinedAt: DateTime(2025)),
      ChannelMember(pubkey: 'agent-1', role: 'bot', joinedAt: DateTime(2025)),
    ];
    final fetch = Completer<List<ChannelMember>>();
    await tester.pumpWidget(
      _buildTestable(
        personalChat: true,
        messages: const [],
        loadMembers: () => fetch.future,
        channelsNotifier: _FakeChannelsNotifier([_testChannel])
          ..listedMembers = listed,
      ),
    );
    await tester.pump();
    final portrait = tester.widget<DmHeaderPortrait>(
      find.descendant(
        of: find.byKey(const ValueKey('dm-header-avatar')),
        matching: find.byType(DmHeaderPortrait),
      ),
    );
    expect(portrait.isAgent, isTrue);
    fetch.complete(listed);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('Solo title opens aligned agent, workspace and member rows', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(402, 1120));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    await _loadPresenceFonts(tester);
    await (FontLoader(
      'BuzzTabler',
    )..addFont(rootBundle.load('assets/fonts/TablerIcons.ttf'))).load();
    await tester.pumpWidget(
      RepaintBoundary(
        child: _buildTestable(
          channel: Channel(
            id: _channelId,
            name: 'Review Solo settings',
            description: '',
            channelType: 'stream',
            labels: const ['buzz.solo'],
            visibility: 'private',
            createdBy: 'self',
            createdAt: DateTime(2025),
            memberCount: 2,
            isMember: true,
          ),
          personalChat: true,
          messages: const [],
          soloAgents: const [
            AgentDirectoryEntry(pubkey: 'agent', displayName: 'Terp'),
          ],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2025),
            ),
          ],
          users: const {
            'agent': UserProfile(pubkey: 'agent', displayName: 'Terp'),
          },
        ),
      ),
    );
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const ValueKey('dm-header-avatar')));
    await tester.pumpAndSettle();
    final quick = find.byKey(const ValueKey('channel-details-actions'));
    expect(
      find.descendant(of: quick, matching: find.byType(BuzzActionTile)),
      findsNWidgets(2),
    );
    expect(
      find.descendant(of: quick, matching: find.text('Mark unread')),
      findsOneWidget,
    );
    expect(find.text('Rename'), findsOneWidget);
    expect(find.text('No workspace'), findsOneWidget);
    expect(find.text('Start a huddle'), findsOneWidget);
    final settings = find.byType(MeChatSettings);
    final agentCard = find
        .ancestor(of: find.text('Agent'), matching: find.byType(AppListCard))
        .first;
    expect(
      find.descendant(of: agentCard, matching: find.text('No workspace')),
      findsNothing,
    );
    expect(
      tester.getTopLeft(agentCard).dy,
      greaterThanOrEqualTo(tester.getBottomLeft(quick).dy),
    );
    expect(
      tester.getBottomLeft(agentCard).dy,
      lessThan(tester.getTopLeft(find.text('Rename')).dy),
    );

    await _capturePresence(tester, 'solo-details-alignment');
    await tester.drag(find.byType(ChannelDetailsPage), const Offset(0, -190));
    await tester.pumpAndSettle();
    final members = find.byKey(const ValueKey('channel-details-members-card'));
    expect(tester.widget<AppListCard>(members).label, isNull);
    expect(
      tester.getTopLeft(settings).dy,
      lessThan(tester.getTopLeft(members).dy),
    );
    expect(
      find.descendant(
        of: find.byKey(const ValueKey('channel-details-avatar')),
        matching: find.byIcon(BuzzIcons.messageCircle),
      ),
      findsOneWidget,
    );
    expect(
      tester.getTopLeft(find.text('Copy conversation name')).dy,
      lessThan(tester.getTopLeft(members).dy),
    );
    final copy = find.byIcon(BuzzIcons.copy);
    final center = tester.getCenter(copy).dx;
    final portraits = find.descendant(
      of: members,
      matching: find.byType(AvatarImage),
    );
    expect(portraits, findsNWidgets(2));
    for (final leading in [
      find.descendant(of: settings, matching: find.byType(AvatarImage)),
      find.byIcon(BuzzIcons.folder),
      find.byIcon(BuzzIcons.plus).first,
      portraits.first,
      portraits.last,
      find.descendant(
        of: find.byKey(const ValueKey('channel-details-channel-card')),
        matching: find.byIcon(BuzzIcons.hash),
      ),
    ]) {
      expect(tester.getCenter(leading).dx, center);
    }
    await tester.scrollUntilVisible(
      find.text('Delete conversation'),
      300,
      scrollable: find
          .descendant(
            of: find.byType(ChannelDetailsPage),
            matching: find.byType(Scrollable),
          )
          .first,
    );
    await tester.pumpAndSettle();
    await _capturePresence(tester, 'solo-details-management');
    expect(find.text('Leave conversation'), findsNothing);
    expect(find.text('Leave conversation'), findsNothing);
    await Scrollable.ensureVisible(
      tester.element(find.text('Agent')),
      alignment: 0.5,
    );
    await tester.pumpAndSettle();
    await tester.tap(find.text('Agent'));
    await tester.pumpAndSettle();
    expect(find.byType(MeAssistantPickerSheet), findsOneWidget);
  });

  testWidgets('a member can leave a shared Solo', (tester) async {
    final channel = Channel(
      id: _channelId,
      name: 'Shared Solo',
      channelType: 'stream',
      labels: const ['buzz.solo'],
      visibility: 'private',
      description: '',
      createdBy: 'other',
      createdAt: DateTime(2025),
      memberCount: 2,
      isMember: true,
    );
    await tester.pumpWidget(
      _buildTestable(
        messages: const [],
        channel: channel,
        members: [
          ChannelMember(
            pubkey: 'self',
            role: 'member',
            joinedAt: DateTime(2025),
          ),
        ],
        home: ChannelDetailsPage(
          channel: channel,
          currentPubkey: 'self',
          onMemberTap: (_, _) {},
        ),
      ),
    );
    await tester.pumpAndSettle();
    await tester.scrollUntilVisible(
      find.text('Leave conversation'),
      300,
      scrollable: find.byType(Scrollable).first,
    );
    expect(find.text('Leave conversation'), findsOneWidget);
    expect(find.text('Delete conversation'), findsNothing);
  });

  for (final fromLauncher in [false, true]) {
    testWidgets(
      'Bestie DM preserves thread replies and ordinary sends: launcher=$fromLauncher',
      (tester) async {
        final sender = _RecordingOrdinarySender();
        final pane = ConversationPaneController();
        addTearDown(pane.dispose);
        if (fromLauncher) {
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = const Size(1100, 800);
          addTearDown(tester.view.reset);
        }
        final dm = Channel(
          id: _channelId,
          name: 'Bestie',
          channelType: 'dm',
          visibility: 'private',
          description: '',
          createdBy: 'self',
          createdAt: DateTime(2026),
          memberCount: 2,
          participantPubkeys: const ['self', 'agent'],
          isMember: true,
        );
        await tester.pumpWidget(
          _buildTestable(
            personalChat: true,
            signingPubkey: 'self',
            bestie: 'agent',
            organization: Stream.value(const MeGroups()),
            channel: dm,
            sender: sender,
            threadReplies: {
              threadIdRoot: [
                _textMsg(
                  id: threadIdA,
                  pubkey: 'agent',
                  content: 'Existing threaded answer',
                  createdAt: 1001,
                  extraTags: [
                    ['e', threadIdRoot, '', 'reply'],
                  ],
                ),
              ],
            },
            messages: [
              _textMsg(
                id: threadIdRoot,
                pubkey: 'self',
                content: 'Original question',
              ),
              _textMsg(
                id: threadIdA,
                pubkey: 'agent',
                content: 'Existing threaded answer',
                createdAt: 1001,
                extraTags: [
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
            ],
            home: fromLauncher
                ? AdaptiveConversationPane(
                    controller: pane,
                    list: Scaffold(
                      body: DefaultAgentLauncher(onChooseAgent: () {}),
                    ),
                  )
                : ChannelDetailPage(
                    channel: dm,
                    initialMessageId: threadIdA,
                    initialThreadRootId: threadIdRoot,
                  ),
          ),
        );
        await tester.pumpAndSettle();
        if (fromLauncher) {
          await tester.tap(find.byType(IconButton));
          await tester.pumpAndSettle();
        }
        if (fromLauncher) {
          expect(pane.selectedId, dm.id);
          expect(find.byType(DefaultAgentLauncher), findsOneWidget);
          expect(
            tester.getRect(find.byType(ChannelDetailPage)).left,
            greaterThan(0),
          );
          expect(find.byType(ThreadDetailPage), findsNothing);
          final row = find.byKey(const ValueKey('message-row-$threadIdRoot'));
          await tester.tap(row);
          await tester.pumpAndSettle();
        }
        expect(find.byType(ThreadDetailPage), findsOneWidget);
        expect(find.text('Existing threaded answer'), findsOneWidget);
        await tester
            .widget<ComposeBar>(find.byType(ComposeBar).last)
            .onSend('Reply in thread', []);
        expect(sender.parents, [threadIdRoot]);
        await tester.pageBack();
        await tester.pumpAndSettle();
        expect(find.byType(ThreadDetailPage), findsNothing);
        await tester
            .widget<ComposeBar>(find.byType(ComposeBar))
            .onSend('Continue here', []);
        expect(sender.sent, ['Reply in thread', 'Continue here']);
        expect(sender.parents, [threadIdRoot, null]);
        expect(
          sender.channels.every((channel) => channel?.id == dm.id),
          isTrue,
        );
        final row = find.byKey(const ValueKey('message-row-$threadIdRoot'));
        await tester.drag(
          find
              .descendant(
                of: row,
                matching: find.byType(LocalSendBubbleSurface),
              )
              .first,
          const Offset(-220, 0),
        );
        await tester.pumpAndSettle();
        expect(find.byType(ThreadDetailPage), findsOneWidget);
        expect(tester.takeException(), isNull);
      },
    );
  }
  testWidgets('a saved Bestie welcome keeps a way to older history', (
    tester,
  ) async {
    List<NostrEvent> hiddenPage(int page) => [
      for (var i = 0; i < 3; i++)
        _systemMsg(
          id: 'join$page-$i',
          payload: {
            'type': 'member_joined',
            'actor': 'user$page-$i',
            'target': 'user$page-$i',
          },
          createdAt: 10000 - page * 10 - i,
        ),
    ];
    final messagesNotifier = _FakeMessagesNotifier(
      hiddenPage(0),
      olderPages: [
        for (var page = 1; page <= 5; page++) hiddenPage(page),
        [_textMsg(id: 'old', pubkey: 'agent', content: 'Older chat')],
      ],
    );
    final dm = Channel(
      id: _channelId,
      name: 'Bestie',
      channelType: 'dm',
      visibility: 'private',
      description: '',
      createdBy: 'self',
      createdAt: DateTime(2026),
      memberCount: 2,
      participantPubkeys: const ['self', 'agent'],
      isMember: true,
    );
    await tester.pumpWidget(
      _buildTestable(
        personalChat: true,
        signingPubkey: 'self',
        bestie: 'agent',
        organization: Stream.value(const MeGroups()),
        channel: dm,
        messages: const [],
        channelMessagesNotifier: messagesNotifier,
        home: const Scaffold(
          body: DefaultAgentLauncher(onChooseAgent: _noAgentChoice),
        ),
      ),
    );
    await tester.pumpAndSettle();
    final container = ProviderScope.containerOf(
      tester.element(find.byType(DefaultAgentLauncher)),
    );
    await saveBestieWelcome(
      container.read(savedPrefsProvider),
      container.read(meSyncProvider),
      _channelId,
      'agent',
    );
    await tester.tap(find.byType(IconButton));
    await tester.pumpAndSettle();

    expect(find.byType(BestieWelcome), findsOneWidget);
    // The welcome bubble reads in the same type as the chat bubbles below it.
    final welcome = tester.widget<MessageContent>(
      find.descendant(
        of: find.byType(BestieWelcome),
        matching: find.byType(MessageContent),
      ),
    );
    expect(welcome.baseStyle?.fontSize, chatBodyTextStyle.fontSize);
    expect(welcome.baseStyle?.height, chatBodyTextStyle.height);
    expect(messagesNotifier.fetchOlderCalls, 5);
    expect(find.text('Load earlier messages'), findsOneWidget);

    await tester.tap(find.text('Load earlier messages'));
    await tester.pumpAndSettle();
    expect(findRichText('Older chat'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });
  for (final hasHistory in [true, false]) {
    testWidgets('a saved Bestie welcome stays at the start of its chat: '
        'history=$hasHistory', (tester) async {
      final dm = Channel(
        id: _channelId,
        name: 'Bestie',
        channelType: 'dm',
        visibility: 'private',
        description: '',
        createdBy: 'self',
        createdAt: DateTime(2026),
        memberCount: 2,
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );
      await tester.pumpWidget(
        _buildTestable(
          personalChat: true,
          signingPubkey: 'self',
          bestie: 'agent',
          organization: Stream.value(const MeGroups()),
          channel: dm,
          messages: [
            if (hasHistory)
              _textMsg(id: threadIdRoot, pubkey: 'agent', content: 'Hello!'),
          ],
          home: const Scaffold(
            body: DefaultAgentLauncher(onChooseAgent: _noAgentChoice),
          ),
        ),
      );
      await tester.pumpAndSettle();
      final container = ProviderScope.containerOf(
        tester.element(find.byType(DefaultAgentLauncher)),
      );
      // Creating a first agent saves this before opening its chat.
      await saveBestieWelcome(
        container.read(savedPrefsProvider),
        container.read(meSyncProvider),
        _channelId,
        'agent',
      );
      await tester.tap(find.byType(IconButton));
      await tester.pumpAndSettle();
      expect(find.byType(ChannelDetailPage), findsOneWidget);
      expect(find.byType(BestieWelcome), findsOneWidget);
      expect(find.text('Hello!'), hasHistory ? findsOneWidget : findsNothing);
      if (!hasHistory) {
        final messages =
            container.read(channelMessagesProvider(_channelId).notifier)
                as _FakeMessagesNotifier;
        messages.setMessages([
          _textMsg(
            id: threadIdRoot,
            pubkey: 'self',
            content: 'My first message',
          ),
        ]);
        await tester.pumpAndSettle();
        expect(find.byType(BestieWelcome), findsOneWidget);
        expect(find.text('My first message'), findsOneWidget);
        tester.state<NavigatorState>(find.byType(Navigator).first).pop();
        await tester.pumpAndSettle();
        await tester.tap(
          find.descendant(
            of: find.byType(DefaultAgentLauncher),
            matching: find.byType(IconButton),
          ),
        );
        await tester.pumpAndSettle();
        expect(find.byType(BestieWelcome), findsOneWidget);
        expect(find.text('My first message'), findsOneWidget);
      }
      expect(tester.takeException(), isNull);
    });
  }
  testWidgets(
    'refresh replaces stale Solo details before opening and sending',
    (tester) async {
      final session = _SoloMetadataRelaySession();
      final solo = _RecordingOrdinarySender();
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          personalChat: true,
          signingPubkey: session.creator,
          useRealChannelProviders: true,
          disableRetries: true,
          relaySessionNotifier: session,
          organization: Stream.value(const MeGroups()),
          soloSender: solo,
          members: [
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2026),
            ),
          ],
          home: Consumer(
            builder: (context, ref, _) => Scaffold(
              body: TextButton(
                onPressed: () async {
                  await ref.read(channelsProvider.notifier).refresh();
                  if (!context.mounted) return;
                  await Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ChannelDetailPage(
                        channel: ref.read(channelsProvider).requireValue.single,
                        personalChat: true,
                      ),
                    ),
                  );
                },
                child: const Text('Open refreshed Solo'),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();
      final container = ProviderScope.containerOf(
        tester.element(find.text('Open refreshed Solo')),
      );
      final initial = container.read(channelsProvider.future);
      await tester.pumpAndSettle();
      await initial;
      final details = container.read(channelDetailsProvider(_channelId).future);
      await tester.pumpAndSettle();
      final stale = await details;
      expect(stale.labels, isEmpty);
      session.solo = true;
      await tester.tap(find.text('Open refreshed Solo'));
      await tester.pumpAndSettle();
      await tester.widget<ComposeBar>(find.byType(ComposeBar)).onSend(
        'After refresh',
        ['agent'],
      );
      expect(solo.sent, ['After refresh']);
      expect(
        (await container.read(
          channelDetailsProvider(_channelId).future,
        )).labels,
        ['buzz.solo'],
      );
      session.solo = false;
      final refresh = container.read(channelsProvider.notifier).refresh();
      await tester.pumpAndSettle();
      await refresh;
      expect(
        (await container.read(
          channelDetailsProvider(_channelId).future,
        )).labels,
        isEmpty,
      );
      await expectLater(
        tester.widget<ComposeBar>(find.byType(ComposeBar)).onSend(
          'After conversion',
          ['agent'],
        ),
        throwsStateError,
      );
      expect(solo.sent, ['After refresh']);
    },
  );

  _loadingReviewTests();
  threadReplyRefreshTests();
  _editAuthorizationTests();
  threadTitleCapsuleTests();
  presenceTests();
  actionRowTests();
  bubbleLayoutTests();
  messageWidthTests();
  swipeReplyTests();
  swipeReplyLinkTests();
  reviewAvatarTests();
  archiveNavigationTests();
  setUp(() async {
    SharedPreferences.setMockInitialValues({});
    _testPrefs = await SharedPreferences.getInstance();
  });

  testWidgets('profile sheet names the author as the channel does', (
    tester,
  ) async {
    final first = 'a' * 64, second = 'b' * 64;
    final users = {
      first: UserProfile(pubkey: first, displayName: 'Scout'),
      second: UserProfile(pubkey: second, displayName: 'Scout'),
    };
    final expected = IdentityNameSources(
      profiles: users,
    ).scope([first, second]).labelFor(first);
    expect(expected, isNot('Scout'));
    await tester.pumpWidget(
      _buildTestable(
        messages: [_textMsg(id: 'm1', pubkey: first, content: 'hello')],
        users: users,
        members: [
          for (final key in [first, second])
            ChannelMember(
              pubkey: key,
              role: 'member',
              joinedAt: DateTime(2025),
            ),
        ],
      ),
    );
    await tester.pumpAndSettle();

    await tester.tap(find.text(expected).first);
    await tester.pumpAndSettle();

    final sheet = find.byType(UserProfileSheet);
    expect(sheet, findsOneWidget);
    expect(
      find.descendant(of: sheet, matching: find.text(expected)),
      findsOneWidget,
    );
  });

  for (final thread in [false, true]) {
    for (final reverse in [false, true]) {
      testWidgets('signed qualified caller thread=$thread reverse=$reverse', (
        tester,
      ) async {
        final first = 'a' * 64, second = 'b' * 64, sibling = 'c' * 64;
        Future<void> tapProfile(String label, String key) async {
          await tester.tap(find.text(label));
          await tester.pumpAndSettle();
          expect(
            tester
                .widget<UserProfileSheet>(find.byType(UserProfileSheet))
                .pubkey,
            key,
          );
          await tester.tap(find.byTooltip('Close sheet'));
          await tester.pumpAndSettle();
        }

        for (final firstName in ['Scout', 'Renamed Scout', first, null]) {
          for (final secondName in [null, 'Scout', 'Renamed Scout', second]) {
            for (final bystander in [null, 'Bob', 'Scout']) {
              final names = {
                first: ?firstName,
                second: ?secondName,
                sibling: 'Alice',
                'd' * 64: ?bystander,
              };
              final keys = [
                first,
                second,
                sibling,
                if (bystander != null) 'd' * 64,
              ];
              final event = _textMsg(
                id: 'qualified',
                pubkey: 'author',
                content: '@Scout @Scout ($second) @Alice @Other (${'e' * 64})',
                extraTags: [
                  for (final key in reverse ? keys.reversed : keys) ['p', key],
                ],
              );
              await tester.pumpWidget(
                _buildTestable(
                  messages: [event],
                  users: {
                    for (final e in names.entries)
                      e.key: UserProfile(pubkey: e.key, displayName: e.value),
                  },
                  threadReplies: const {'qualified': []},
                  initialThreadRootId: thread ? 'qualified' : null,
                  // 48 mounts each open the sheet twice; skip its motion.
                  disableAnimations: true,
                ),
              );
              await tester.pumpAndSettle();
              await tapProfile('Scout (bbbbbbbb…bbbb)', second);
              expect(find.text('Scout'), findsNothing);
              expect(find.text('Bob'), findsNothing);
              if (firstName != null) expect(find.text(firstName), findsNothing);
              expect(find.text('Other (eeeeeeee…eeee)'), findsNothing);
              await tapProfile('Alice', sibling);
              expect(tester.takeException(), isNull);
              await tester.pumpWidget(const SizedBox.shrink());
              await tester.pumpAndSettle();
            }
          }
        }
      });
    }
  }

  group('ChannelDetailPage', () {
    testWidgets(
      'bot-role author avatars stay squircles in channel and thread',
      (tester) async {
        final message = _textMsg(
          id: threadIdBotDashMessage,
          pubkey: 'bot',
          content: 'Bot message',
        );
        final reply = _textMsg(
          id: 'bot-reply',
          pubkey: 'alice',
          content: 'Reply to bot',
          createdAt: 1100,
          extraTags: const [
            ['e', threadIdBotDashMessage, '', 'reply'],
          ],
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [message, reply],
            users: const {
              'bot': UserProfile(pubkey: 'bot', displayName: 'Bot'),
            },
            loadChannelBotPubkeys: () async => const {'bot'},
            threadReplies: {
              threadIdBotDashMessage: [reply],
            },
          ),
        );
        await tester.pumpAndSettle();

        AvatarImage avatarIn(Finder row) => tester.widget<AvatarImage>(
          find.descendant(
            of: row,
            matching: find.byWidgetPredicate(
              (widget) =>
                  widget is AvatarImage &&
                  widget.radius == messageAvatarSize / 2,
            ),
          ),
        );
        expect(
          avatarIn(
            find.byKey(const ValueKey('message-row-$threadIdBotDashMessage')),
          ).isAgent,
          isTrue,
        );

        await tester.tap(
          find.byKey(const ValueKey('message-row-$threadIdBotDashMessage')),
        );
        await tester.pumpAndSettle();
        expect(
          avatarIn(
            find.byKey(
              const ValueKey('thread-message-row-$threadIdBotDashMessage'),
            ),
          ).isAgent,
          isTrue,
        );
      },
    );

    for (final profile in [true]) {
      testWidgets('presence observation failure is unknown: profile=$profile', (
        tester,
      ) async {
        final relay = PresenceTestRelay();
        final semantics = tester.ensureSemantics();
        final dm = Channel(
          id: _channelId,
          name: 'DM',
          channelType: 'dm',
          visibility: 'private',
          description: '',
          createdBy: 'self',
          createdAt: DateTime(2025),
          memberCount: 2,
          participants: const ['Self', 'Alice'],
          participantPubkeys: const ['self', 'alice'],
          isMember: true,
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            channel: dm,
            relaySessionNotifier: relay,
            home: profile ? const UserProfileSheet(pubkey: 'alice') : null,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();
        void check(String label) {
          if (profile) {
            expect(find.text(label), findsOneWidget);
            expect(find.bySemanticsLabel('Presence: $label'), findsOneWidget);
            expect(find.bySemanticsLabel(label), findsNothing);
          } else {
            expect(
              tester
                  .widget<Text>(
                    find.byKey(const ValueKey('dm-header-presence')),
                  )
                  .data,
              label,
            );
            expect(
              find.byKey(const ValueKey('dm-header-avatar')),
              findsOneWidget,
            );
          }
          if (label != 'Offline') expect(find.text('Offline'), findsNothing);
        }

        check('Unknown');
        expect(relay.queries.single.authors, ['alice']);
        relay.results.removeAt(0).complete([
          presenceEvent('relay', 'online', subject: 'alice', timestamp: 20),
        ]);
        await tester.pumpAndSettle();
        check('Online');
        await tester.pump(const Duration(seconds: 60));
        final stale = relay.results.removeAt(0);
        relay.emit(presenceEvent('alice', 'offline', timestamp: 10));
        await tester.pump();
        check('Online');
        stale.complete([]);
        await tester.pumpAndSettle();
        check('Online');
        relay.results.removeAt(0).complete([
          presenceEvent('relay', 'away', subject: 'alice', timestamp: 20),
        ]);
        await tester.pumpAndSettle();
        check('Away');
        await tester.pump(const Duration(seconds: 60));
        relay.results.removeAt(0).completeError(Exception('unavailable'));
        await tester.pumpAndSettle();
        check('Unknown');
        await tester.pump(const Duration(seconds: 60));
        relay.results.removeAt(0).complete([]);
        await tester.pumpAndSettle();
        check('Offline');
        relay.emit(presenceEvent('alice', 'online', timestamp: 21));
        await tester.pumpAndSettle();
        check('Online');
        relay.emit(presenceEvent('alice', 'offline', timestamp: 22));
        await tester.pumpAndSettle();
        check('Offline');
        semantics.dispose();
      });
    }

    testWidgets('centers a tappable DM title below its counterpart avatar', (
      tester,
    ) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          relaySessionNotifier: PresenceTestRelay()..emptySnapshots = true,
          channel: dmChannel,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
      final name = tester.widget<Text>(
        find.byKey(const ValueKey('dm-header-name')),
      );
      expect(find.byKey(const ValueKey('dm-header-presence')), findsNothing);
      final portrait = tester.getRect(
        find.byKey(const ValueKey('dm-header-avatar')),
      );
      final titleRect = tester.getRect(
        find.byKey(const ValueKey('dm-header-settings-trigger')),
      );
      expect(portrait.size, const Size(36, 36));
      expect(portrait.center.dy, titleRect.center.dy);
      expect(titleRect.contains(portrait.topLeft), isTrue);
      expect(name.style?.fontSize, 16);
      expect(name.style?.fontWeight, FontWeight.w600);
      expect(titleRect.height, greaterThanOrEqualTo(48));
      final semantics = tester.ensureSemantics();
      expect(
        tester
            .getSemantics(
              find.byKey(const ValueKey('dm-header-settings-trigger')),
            )
            .flagsCollection
            .isButton,
        isTrue,
      );
      semantics.dispose();
      await tester.tap(
        find.byKey(const ValueKey('dm-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      expect(find.byType(ChannelDetailsPage), findsOneWidget);
      Navigator.of(tester.element(find.byType(ChannelDetailsPage))).pop();
      await tester.pumpAndSettle();
      expect(find.byTooltip('View members'), findsNothing);
      expect(find.byTooltip('Start Huddle'), findsOneWidget);
    });

    testWidgets('a DM member can add people from its details', (tester) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          relaySessionNotifier: PresenceTestRelay()..emptySnapshots = true,
          channel: dmChannel,
          members: [
            for (final key in ['self', 'alice'])
              ChannelMember(
                pubkey: key,
                role: 'member',
                joinedAt: DateTime(2025),
              ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('dm-header-settings-trigger')),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('channel-details-edit-action')),
        findsNothing,
      );
      await tester.tap(
        find.byKey(const ValueKey('channel-details-add-action')),
      );
      await tester.pumpAndSettle();
      expect(find.byType(AddChannelMembersSheet), findsOneWidget);

      // The DM grows in place: its details show it as a group.
      expect(
        find.byKey(const ValueKey('channel-details-members-card')),
        findsNothing,
      );
      tester
          .widget<AddChannelMembersSheet>(find.byType(AddChannelMembersSheet))
          .onAddedToDm!(
        Channel(
          id: _channelId,
          name: 'DM',
          channelType: 'dm',
          visibility: 'private',
          description: 'Direct message',
          createdBy: 'self',
          createdAt: DateTime(2025),
          memberCount: 3,
          participants: const ['Self', 'Alice', 'Robin'],
          participantPubkeys: const ['self', 'alice', 'robin'],
          isMember: true,
        ),
      );
      Navigator.of(
        tester.element(find.byType(AddChannelMembersSheet)),
      ).pop(true);
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('channel-details-members-card')),
        findsOneWidget,
      );
    });

    testWidgets('the moderation DM offers no Add', (tester) async {
      final relayAuthor = 'b' * 64;
      final moderationDm = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: relayAuthor,
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Moderation'],
        participantPubkeys: ['self', relayAuthor],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          relaySessionNotifier: PresenceTestRelay()..emptySnapshots = true,
          channel: moderationDm,
          members: [
            for (final key in ['self', relayAuthor])
              ChannelMember(
                pubkey: key,
                role: 'member',
                joinedAt: DateTime(2025),
              ),
          ],
          extraOverrides: [
            activeCommunityProvider.overrideWith(
              (ref) async => Community(
                id: 'community',
                name: 'Community',
                relayUrl: 'wss://relay.example',
                addedAt: DateTime(2025),
              ),
            ),
            relayAuthorProvider(
              'wss://relay.example',
            ).overrideWith((ref) async => relayAuthor),
          ],
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('dm-header-settings-trigger')),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('channel-details-pin-action')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('channel-details-add-action')),
        findsNothing,
      );
    });

    testWidgets('labels unnamed DMs with the participant key', (tester) async {
      const a11ce =
          'a11ce00000000000000000000000000000000000000000000000000000000000';
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: [shortPubkey(a11ce), 'Self'],
        participantPubkeys: const [a11ce, 'self'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(messages: const [], channel: dmChannel),
      );
      await tester.pumpAndSettle();

      expect(
        tester.widget<Text>(find.byKey(const ValueKey('dm-header-name'))).data,
        shortPubkey(a11ce),
      );
      expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
    });

    testWidgets('labels DMs with the non-self counterpart', (tester) async {
      const b0b =
          'b0b0000000000000000000000000000000000000000000000000000000000000';
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: ['Self', shortPubkey(b0b)],
        participantPubkeys: const ['self', b0b],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(messages: const [], channel: dmChannel),
      );
      await tester.pumpAndSettle();

      expect(
        tester.widget<Text>(find.byKey(const ValueKey('dm-header-name'))).data,
        shortPubkey(b0b),
      );
      expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
    });

    testWidgets('shows the header avatar for bot-role DM participants', (
      tester,
    ) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'Bot DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message with a bot',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Bot'],
        participantPubkeys: const ['self', 'bot'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          relaySessionNotifier: PresenceTestRelay()..emptySnapshots = true,
          channel: dmChannel,
          loadChannelBotPubkeys: () async => const {'bot'},
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
    });

    testWidgets('hides the Huddle action in a one-to-one agent DM', (
      tester,
    ) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message with an agent',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          users: const {
            'agent': UserProfile(
              pubkey: 'agent',
              displayName: 'Agent',
              ownerPubkey: 'owner',
            ),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
      expect(find.byKey(const ValueKey('channel-huddle-button')), findsNothing);
      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('starts a Codex DM huddle and invites the agent before audio', (
      tester,
    ) async {
      final dm = Channel(
        id: _channelId,
        name: 'Codex',
        description: '',
        channelType: 'dm',
        visibility: 'private',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );
      final relay = _VoiceDmRelaySession();
      final transport = _HuddleTestTransport();
      List<String>? invited;
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dm,
          signingPubkey: 'self',
          voiceAgents: const {'agent'},
          users: const {
            'agent': UserProfile(
              pubkey: 'agent',
              displayName: 'Codex',
              ownerPubkey: 'self',
            ),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          relaySessionNotifier: relay,
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) {
            expect(invited, ['agent']);
            return transport;
          },
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onAddMembers: (_, pubkeys) async => invited = pubkeys,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsOneWidget);
      await tester.tap(find.byKey(const ValueKey('channel-huddle-button')));
      await tester.pumpAndSettle();
      expect(
        find.textContaining('Keep Buzz open on the desktop'),
        findsOneWidget,
      );
      await tester.tap(find.widgetWithText(FilledButton, 'Start Huddle'));
      await tester.pumpAndSettle();
      expect(invited, ['agent']);
      expect(relay.publishedKinds, contains(EventKind.huddleStarted));
      expect(
        find.byKey(const ValueKey('huddle-local-participant')),
        findsOneWidget,
      );
      expect(find.text('Connecting to your agent…'), findsOneWidget);
      expect(
        find.byKey(const ValueKey('huddle-participant-avatar-agent')),
        findsNothing,
      );
      await tester.pump(const Duration(seconds: 16));
      expect(
        find.textContaining('Your agent has not connected.'),
        findsOneWidget,
      );
      transport.emitPeerJoin(
        const HuddlePeer(pubkey: 'agent', peerIndex: 3, epoch: 0),
      );
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('huddle-participant-avatar-agent')),
        findsOneWidget,
      );
      expect(
        find.textContaining('Your agent has not connected.'),
        findsNothing,
      );
      expect(find.text('Connecting to your agent…'), findsNothing);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump(const Duration(milliseconds: 100));
    });

    testWidgets('revalidates Codex eligibility after the confirmation opens', (
      tester,
    ) async {
      final dm = Channel(
        id: _channelId,
        name: 'Codex',
        description: '',
        channelType: 'dm',
        visibility: 'private',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );
      final relay = _VoiceDmRelaySession();
      final eligible = <String>{'agent'};
      List<String>? invited;
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dm,
          signingPubkey: 'self',
          voiceAgents: eligible,
          users: const {
            'agent': UserProfile(
              pubkey: 'agent',
              displayName: 'Codex',
              ownerPubkey: 'self',
            ),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          relaySessionNotifier: relay,
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) {
            fail('A removed agent must not open audio');
          },
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onAddMembers: (_, pubkeys) async => invited = pubkeys,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsOneWidget);
      await tester.tap(find.byKey(const ValueKey('channel-huddle-button')));
      await tester.pumpAndSettle();
      expect(
        find.textContaining('Keep Buzz open on the desktop'),
        findsOneWidget,
      );
      eligible.clear();
      await tester.tap(find.widgetWithText(FilledButton, 'Start Huddle'));
      await tester.pumpAndSettle();
      expect(invited, isNull);
      expect(relay.publishedKinds, isNot(contains(EventKind.huddleStarted)));
      expect(
        find.text('This agent is no longer available for voice.'),
        findsOneWidget,
      );
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump(const Duration(milliseconds: 100));
    });

    for (final recovery in ['timeline', 'call page']) {
      testWidgets('Codex DM $recovery recovery reinvites agent', (
        tester,
      ) async {
        final dm = Channel(
          id: _channelId,
          name: 'Codex',
          description: '',
          channelType: 'dm',
          visibility: 'private',
          createdBy: 'self',
          createdAt: DateTime(2025),
          memberCount: 2,
          participants: const ['Self', 'Agent'],
          participantPubkeys: const ['self', 'agent'],
          isMember: true,
        );
        final relay = _VoiceDmRelaySession();
        var connections = 0;
        var invitations = 0;
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'old-voice',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
              ),
            ],
            channel: dm,
            signingPubkey: 'self',
            voiceAgents: const {'agent'},
            huddleMembers: [
              ChannelMember(
                pubkey: 'agent',
                role: 'bot',
                joinedAt: DateTime(2025),
              ),
            ],
            users: const {
              'agent': UserProfile(
                pubkey: 'agent',
                displayName: 'Codex',
                ownerPubkey: 'self',
              ),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relay,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) {
              connections++;
              if (connections == 1) {
                return _HuddleTestTransport(
                  connectError: const HuddleTransportError(
                    code: HuddleTransportErrorCode.relayRejected,
                    message: 'not a member',
                  ),
                );
              }
              expect(invitations, 1);
              return _HuddleTestTransport();
            },
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onAddMembers: (_, keys) async {
                expect(keys, ['agent']);
                invitations++;
              },
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        if (recovery == 'timeline') {
          await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
          await tester.pumpAndSettle();
          await tester.tap(find.widgetWithText(FilledButton, 'Start new'));
        } else {
          await tester.tap(find.byKey(const ValueKey('huddle-retry')));
        }
        await tester.pumpAndSettle();
        expect(connections, 2);
        expect(invitations, 1);
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump(const Duration(milliseconds: 100));
      });
    }

    testWidgets('existing Codex DM call asks before inviting the agent', (
      tester,
    ) async {
      final dm = Channel(
        id: _channelId,
        name: 'Codex',
        description: '',
        channelType: 'dm',
        visibility: 'private',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );
      final roomMembers = <ChannelMember>[];
      final transport = _HuddleTestTransport();
      var invitations = 0;
      var connections = 0;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'uninvited-voice',
              kind: EventKind.huddleStarted,
              pubkey: 'self',
              createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
            ),
          ],
          channel: dm,
          signingPubkey: 'self',
          voiceAgents: const {'agent'},
          huddleMembers: roomMembers,
          users: const {
            'agent': UserProfile(
              pubkey: 'agent',
              displayName: 'Codex',
              ownerPubkey: 'self',
            ),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          relaySessionNotifier: _VoiceDmRelaySession(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) {
            connections++;
            expect(invitations, 1);
            return transport;
          },
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onAddMembers: (_, keys) async {
              expect(keys, ['agent']);
              roomMembers.add(
                ChannelMember(
                  pubkey: 'agent',
                  role: 'bot',
                  joinedAt: DateTime(2025),
                ),
              );
              ref.invalidate(channelMembersProvider(_huddleChannelId));
              invitations++;
            },
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();
      expect(find.text('Invite your agent?'), findsOneWidget);
      expect(invitations, 0);
      expect(connections, 0);
      await tester.tap(find.widgetWithText(FilledButton, 'Invite and join'));
      await tester.pumpAndSettle();
      expect(connections, 1);
      expect(invitations, 1);
      expect(
        find.byKey(const ValueKey('huddle-participant-avatar-agent')),
        findsNothing,
      );
      await tester.pump(const Duration(seconds: 16));
      expect(
        find.textContaining('Your agent has not connected.'),
        findsOneWidget,
      );
      transport.emitPeerJoin(
        const HuddlePeer(pubkey: 'agent', peerIndex: 3, epoch: 0),
      );
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('huddle-participant-avatar-agent')),
        findsOneWidget,
      );
      expect(
        find.textContaining('Your agent has not connected.'),
        findsNothing,
      );
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump(const Duration(milliseconds: 100));
    });

    testWidgets('hides the Huddle action for a channel bot DM', (tester) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'Bot DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message with a channel bot',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Bot'],
        participantPubkeys: const ['self', 'bot'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          loadChannelBotPubkeys: () async => const {'bot'},
          users: const {'bot': UserProfile(pubkey: 'bot', displayName: 'Bot')},
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('channel-huddle-button')), findsNothing);
      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps the Huddle action hidden while agent identity loads', (
      tester,
    ) async {
      final directoryCompleter = Completer<List<AgentDirectoryEntry>>();
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          loadAgentDirectory: () => directoryCompleter.future,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pump();

      expect(find.byKey(const ValueKey('channel-huddle-button')), findsNothing);
      expect(find.byTooltip('Start Huddle'), findsNothing);

      directoryCompleter.complete(const []);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsOneWidget);
    });

    testWidgets('preloads DM participant profiles without a member snapshot', (
      tester,
    ) async {
      final preloadedPubkeys = <String>[];
      final userCache = _FakeUserCacheNotifier(
        const {},
        preload: (pubkeys) async {
          preloadedPubkeys.addAll(pubkeys);
          return true;
        },
      );
      final dmChannel = Channel(
        id: _channelId,
        name: 'Human DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          userCacheNotifier: userCache,
        ),
      );
      await tester.pumpAndSettle();

      expect(preloadedPubkeys, containsAll(const ['self', 'alice']));
      expect(find.byTooltip('Start Huddle'), findsOneWidget);
    });

    testWidgets('force-refreshes cached profiles before enabling Huddle', (
      tester,
    ) async {
      late final _FakeUserCacheNotifier userCache;
      userCache = _FakeUserCacheNotifier(
        const {
          'agent': UserProfile(pubkey: 'agent', displayName: 'Cached Human'),
        },
        preload: (_) async {
          await Future<void>.delayed(Duration.zero);
          userCache.replace(
            const UserProfile(
              pubkey: 'agent',
              displayName: 'Agent',
              ownerPubkey: 'owner',
            ),
          );
          return true;
        },
      );
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          userCacheNotifier: userCache,
        ),
      );
      await tester.pumpAndSettle();

      expect(userCache.state['agent']?.ownerPubkey, 'owner');
      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps Huddle hidden when live owner profile beats refresh', (
      tester,
    ) async {
      final owner = nostr.Keys.generate();
      final agent = nostr.Keys.generate();
      final profileRefresh = Completer<List<NostrEvent>>();
      final relaySession = _IdentityUpdateRelaySession(
        profileRefresh: profileRefresh.future,
      );
      final userCache = UserCacheNotifier();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: ['self', agent.public],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          userCacheNotifier: userCache,
          relaySessionNotifier: relaySession,
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: agent.public,
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pump();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.emitProfile(
        _profileEvent(
          id: 'newer-agent',
          pubkey: agent.public,
          createdAt: 2,
          name: 'Agent',
          tags: [_authTag(owner, agent.public)],
        ),
      );
      profileRefresh.complete([
        _profileEvent(
          id: 'older-human',
          pubkey: agent.public,
          createdAt: 1,
          name: 'Human',
        ),
      ]);
      await tester.pumpAndSettle();

      expect(userCache.state[agent.public]?.ownerPubkey, owner.public);
      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps Huddle hidden while a verified owner profile loads', (
      tester,
    ) async {
      final profilePreloadCompleter = Completer<bool>();
      final userCache = _FakeUserCacheNotifier(
        const {},
        preload: (_) => profilePreloadCompleter.future,
      );
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          userCacheNotifier: userCache,
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'agent',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pump();

      expect(find.byTooltip('Start Huddle'), findsNothing);

      userCache.replace(
        const UserProfile(
          pubkey: 'agent',
          displayName: 'Agent',
          ownerPubkey: 'owner',
        ),
      );
      profilePreloadCompleter.complete(true);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('rechecks verified owner profiles after reconnect', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final reconnectPreloadCompleter = Completer<bool>();
      var memberPreloadCount = 0;
      var blockMemberPreload = false;
      final userCache = _FakeUserCacheNotifier(
        const {},
        preload: (pubkeys) {
          if (pubkeys.length == 1) return Future.value(true);
          memberPreloadCount++;
          return blockMemberPreload
              ? reconnectPreloadCompleter.future
              : Future.value(true);
        },
      );
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          userCacheNotifier: userCache,
          relaySessionNotifier: relaySession,
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'agent',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsOneWidget);
      final memberPreloadsBeforeReconnect = memberPreloadCount;
      blockMemberPreload = true;

      relaySession.disconnect();
      await tester.pump();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.connect();
      await tester.pump();
      expect(memberPreloadCount, greaterThan(memberPreloadsBeforeReconnect));
      expect(find.byTooltip('Start Huddle'), findsNothing);

      userCache.replace(
        const UserProfile(
          pubkey: 'agent',
          displayName: 'Agent',
          ownerPubkey: 'owner',
        ),
      );
      reconnectPreloadCompleter.complete(true);
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
      await tester.pump(const Duration(milliseconds: 500));
    });

    testWidgets('keeps directory-only agent Huddle hidden after disconnect', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          loadAgentDirectory: () async => const [
            AgentDirectoryEntry(pubkey: 'agent'),
          ],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'agent',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.disconnect();
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps bot-role-only Huddle hidden after disconnect', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Bot DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Bot'],
        participantPubkeys: const ['self', 'bot'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          loadChannelBotPubkeys: () async => const {'bot'},
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'bot',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.disconnect();
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps Huddle hidden until bot-role replay reaches EOSE', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Human DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          watchChannelMembershipUpdates: true,
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsOneWidget);

      relaySession.beginMembershipReplay();
      await tester.pump();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.emitReplayedMembership(
        NostrEvent(
          id: 'membership-self',
          pubkey: 'relay',
          createdAt: 1,
          kind: 39002,
          tags: const [
            ['d', _channelId],
            ['p', 'self'],
          ],
          content: '',
          sig: 'sig',
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.emitReplayedMembership(
        NostrEvent(
          id: 'membership-bot',
          pubkey: 'relay',
          createdAt: 2,
          kind: 39002,
          tags: const [
            ['d', _channelId],
            ['p', 'self'],
            ['p', 'alice', '', 'bot'],
          ],
          content: '',
          sig: 'sig',
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.finishMembershipReplay();
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps the Huddle action hidden when identity loading fails', (
      tester,
    ) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          loadAgentOwners: () => Future.error('identity unavailable'),
          disableRetries: true,
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps the Huddle action hidden when member preload fails', (
      tester,
    ) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Agent'],
        participantPubkeys: const ['self', 'agent'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          loadMembers: () => Future.error('members unavailable'),
          disableRetries: true,
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('hides Huddle when a participant becomes an agent live', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Human DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      var directoryLoadCount = 0;
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          loadAgentDirectory: () async {
            directoryLoadCount++;
            return directoryLoadCount == 1
                ? const []
                : const [AgentDirectoryEntry(pubkey: 'alice')];
          },
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'alice',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(relaySession.identityFilter?.kinds, const [0, 10100]);
      expect(relaySession.identityFilter?.authors, contains('alice'));
      expect(relaySession.identityFilter?.limit, 100);
      expect(find.byTooltip('Start Huddle'), findsOneWidget);

      relaySession.emitAgentProfile(pubkey: 'alice');
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('keeps Huddle hidden while identity replay retries', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Human DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'alice',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsOneWidget);

      relaySession.retryIdentitySubscription();
      await tester.pump();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.emitAgentProfile(pubkey: 'alice');
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsNothing);

      relaySession.readyIdentitySubscription();
      await tester.pumpAndSettle();
      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets('queries DM participants directly for agent identity', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession();
      final dmChannel = Channel(
        id: _channelId,
        name: 'Human DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'alice',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(relaySession.directIdentityFilter?.kinds, const [10100]);
      expect(
        relaySession.directIdentityFilter?.authors,
        containsAll(const ['self', 'alice']),
      );
      expect(relaySession.directIdentityFilter?.limit, 2);
    });

    testWidgets('hides Huddle for an agent found by direct DM lookup', (
      tester,
    ) async {
      final relaySession = _IdentityUpdateRelaySession()
        ..directIdentityProfiles = const [
          NostrEvent(
            id: 'old-agent-profile',
            pubkey: 'alice',
            createdAt: 1,
            kind: 10100,
            tags: [],
            content: '{"name":"Agent"}',
            sig: 'sig',
          ),
        ];
      final dmChannel = Channel(
        id: _channelId,
        name: 'Agent DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          relaySessionNotifier: relaySession,
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'alice',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('Start Huddle'), findsNothing);
    });

    testWidgets(
      'keeps Huddle hidden if the live identity subscription closes',
      (tester) async {
        final relaySession = _IdentityUpdateRelaySession();
        final dmChannel = Channel(
          id: _channelId,
          name: 'Human DM',
          channelType: 'dm',
          visibility: 'private',
          description: 'Direct message',
          createdBy: 'self',
          createdAt: DateTime(2025),
          memberCount: 2,
          participants: const ['Self', 'Alice'],
          participantPubkeys: const ['self', 'alice'],
          isMember: true,
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            channel: dmChannel,
            relaySessionNotifier: relaySession,
            members: [
              ChannelMember(
                pubkey: 'self',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
              ChannelMember(
                pubkey: 'alice',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
            ],
          ),
        );
        await tester.pumpAndSettle();

        expect(find.byTooltip('Start Huddle'), findsOneWidget);

        relaySession.closeIdentitySubscription();
        await tester.pump();

        expect(find.byTooltip('Start Huddle'), findsNothing);
      },
    );

    testWidgets('opens group DM members from the centered title', (
      tester,
    ) async {
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Group direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 3,
        participants: const ['Self', 'Alice', 'Bob'],
        participantPubkeys: const ['self', 'alice', 'bob'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dmChannel,
          members: ['self', 'alice', 'bob']
              .map(
                (pubkey) => ChannelMember(
                  pubkey: pubkey,
                  role: 'member',
                  joinedAt: DateTime(2025),
                ),
              )
              .toList(),
          knownAgentPubkeys: const {'alice'},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byTooltip('View members'), findsNothing);
      expect(find.byTooltip('Start Huddle'), findsOneWidget);
      expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
      expect(find.byKey(const ValueKey('dm-header-presence')), findsNothing);
      await tester.tap(
        find.byKey(const ValueKey('dm-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      expect(find.byType(ChannelDetailsPage), findsOneWidget);
      expect(
        find.byKey(const ValueKey('channel-details-members-card')),
        findsOneWidget,
      );
    });

    testWidgets(
      'restores the previous channel replay priority after a nested pop',
      (tester) async {
        final channelA = _channel(id: 'channel-a', name: 'channel A');
        final channelB = _channel(id: 'channel-b', name: 'channel B');
        final socket = _RecordingRelaySocket();
        final relaySession = RelaySessionNotifier();
        relaySession.debugAttachSocketForTest(socket);

        final subscribeB = relaySession.subscribe(
          _filterForChannel(channelB.id),
          (_) {},
        );
        relaySession.debugHandleMessage(['EOSE', 'l-1']);
        await subscribeB;
        final subscribeA = relaySession.subscribe(
          _filterForChannel(channelA.id),
          (_) {},
        );
        relaySession.debugHandleMessage(['EOSE', 'l-2']);
        await subscribeA;

        await tester.pumpWidget(
          _buildNavigationTestable(
            channelA: channelA,
            channelB: channelB,
            relaySession: relaySession,
          ),
        );
        await tester.pumpAndSettle();

        final navigator = Navigator.of(
          tester.element(find.byType(ChannelDetailPage)),
        );
        navigator.push(
          MaterialPageRoute<void>(
            builder: (_) => ChannelDetailPage(channel: channelB),
          ),
        );
        await tester.pumpAndSettle();
        navigator.pop();
        await tester.pumpAndSettle();

        socket.messages.clear();
        await relaySession.debugReplayLiveSubscriptions();

        expect(_replayedChannelIds(socket), [channelA.id, channelB.id]);
      },
    );

    testWidgets(
      'keeps replacement channel replay priority after old route disposal',
      (tester) async {
        final channelA = _channel(id: 'channel-a', name: 'channel A');
        final channelB = _channel(id: 'channel-b', name: 'channel B');
        final socket = _RecordingRelaySocket();
        final relaySession = RelaySessionNotifier();
        relaySession.debugAttachSocketForTest(socket);

        final subscribeA = relaySession.subscribe(
          _filterForChannel(channelA.id),
          (_) {},
        );
        relaySession.debugHandleMessage(['EOSE', 'l-1']);
        await subscribeA;
        final subscribeB = relaySession.subscribe(
          _filterForChannel(channelB.id),
          (_) {},
        );
        relaySession.debugHandleMessage(['EOSE', 'l-2']);
        await subscribeB;

        await tester.pumpWidget(
          _buildNavigationTestable(
            channelA: channelA,
            channelB: channelB,
            relaySession: relaySession,
          ),
        );
        await tester.pumpAndSettle();

        Navigator.of(
          tester.element(find.byType(ChannelDetailPage)),
        ).pushReplacement(
          MaterialPageRoute<void>(
            builder: (_) => ChannelDetailPage(channel: channelB),
          ),
        );
        await tester.pumpAndSettle();

        socket.messages.clear();
        await relaySession.debugReplayLiveSubscriptions();

        expect(_replayedChannelIds(socket), [channelB.id, channelA.id]);
      },
    );

    testWidgets('keeps the loaded timeline visible during reconnect', (
      tester,
    ) async {
      final relaySession = _ReconnectingRelaySession();
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content:
                  'Existing message\n![photo](https://example.com/loading.jpg)',
              extraTags: [
                [
                  'imeta',
                  'url https://example.com/loading.jpg',
                  'm image/jpeg',
                  'dim 1200x2400',
                ],
              ],
            ),
          ],
          relaySessionNotifier: relaySession,
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(seconds: 3));
      expect(
        tester.widget<SkeletonReveal>(find.byType(SkeletonReveal)).loading,
        isFalse,
      );
      expect(
        tester
            .widget<Opacity>(find.byKey(const Key('skeleton-reveal-content')))
            .opacity,
        1,
      );
      expect(
        tester
            .widget<Opacity>(
              find.byKey(const Key('skeleton-reveal-placeholder')),
            )
            .opacity,
        0,
      );
      relaySession.connect();
      await tester.pumpAndSettle();
      expect(
        tester.widget<SkeletonReveal>(find.byType(SkeletonReveal)).loading,
        isFalse,
      );
    });

    testWidgets('shows the first-load connection skeleton immediately', (
      tester,
    ) async {
      final relaySession = _ReconnectingRelaySession();
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: _FakeMessagesNotifier(
            const [],
            hasLoadedMessages: false,
          ),
          relaySessionNotifier: relaySession,
        ),
      );
      await tester.pump();

      expect(
        tester.widget<SkeletonReveal>(find.byType(SkeletonReveal)).loading,
        isTrue,
      );
      expect(
        tester
            .widget<Opacity>(
              find.byKey(const Key('skeleton-reveal-placeholder')),
            )
            .opacity,
        1,
      );
      expect(
        tester
            .widget<Semantics>(
              find.byKey(const Key('channel-detail-connection-skeleton')),
            )
            .properties
            .label,
        'Reconnecting',
      );
    });

    testWidgets(
      'shows the title refresh bar while a loaded timeline reconnects',
      (tester) async {
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);
        final relaySession = _ReconnectingRelaySession(
          initialStatus: SessionStatus.connected,
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _textMsg(
                id: 'msg1',
                pubkey: 'alice',
                content: 'Existing message',
              ),
            ],
            relaySessionNotifier: relaySession,
          ),
        );
        await tester.pumpAndSettle();
        final navigationBar = find.byWidgetPredicate(
          (w) => w is UiKitView && w.viewType == 'buzz/ios_navigation_bar',
        );
        final view = tester.widget<UiKitView>(navigationBar);
        Map<Object?, Object?> payload = view.creationParams! as Map;
        expect(payload['titleRefreshing'], isFalse);
        const channel = MethodChannel('buzz/ios_navigation_bar/198');
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          channel,
          (call) async {
            if (call.method == 'configure') payload = call.arguments as Map;
            return null;
          },
        );
        addTearDown(
          () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            channel,
            null,
          ),
        );
        view.onPlatformViewCreated!(198);
        await tester.pump();

        relaySession.setReconnecting();
        await tester.pump();
        expect(payload['titleRefreshing'], isTrue);
        expect(
          payload['titleRefreshColor'],
          ChatColors.of(tester.element(navigationBar)).outgoing.toARGB32(),
        );

        relaySession.connect();
        await tester.pumpAndSettle();
        expect(payload['titleRefreshing'], isFalse);
        debugDefaultTargetPlatformOverride = null;
      },
    );

    testWidgets('keeps loaded forum content visible during reconnect', (
      tester,
    ) async {
      final relaySession = _ReconnectingRelaySession();
      final forumChannel = Channel(
        id: _channelId,
        name: 'design-forum',
        channelType: 'forum',
        visibility: 'open',
        description: 'Talk through design changes',
        createdBy: 'abc123',
        createdAt: DateTime(2025),
        memberCount: 5,
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: forumChannel,
          relaySessionNotifier: relaySession,
        ),
      );
      await tester.pump();

      expect(find.byType(SkeletonReveal), findsNothing);
      expect(find.byKey(const Key('forum-connection-skeleton')), findsNothing);

      await tester.pump(const Duration(milliseconds: 1999));
      expect(find.byKey(const Key('forum-connection-skeleton')), findsNothing);

      await tester.pump(const Duration(milliseconds: 1));
      await tester.pump();
      expect(find.byKey(const Key('forum-connection-skeleton')), findsNothing);
      expect(find.byType(SkeletonReveal), findsNothing);
    });

    testWidgets('reading the bottom writes the catch-up mark after the dwell', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'First',
              createdAt: 1100,
            ),
            _textMsg(
              id: 'msg2',
              pubkey: 'alice',
              content: 'Latest',
              createdAt: 1200,
            ),
          ],
          readStateNotifier: readState,
        ),
      );

      expect(tester.takeException(), isNull);
      await tester.pump();
      // Opening the channel does not read it; holding still at the bottom
      // does, without moving the channel mark.
      expect(readState.markedContexts, isEmpty);

      await tester.pump(const Duration(milliseconds: 300));

      expect(readState.markedContexts, {_channelId: 1200});
      expect(tester.takeException(), isNull);
    });

    testWidgets('opening an archived Solo chat reads a tall newest mention', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final solo = Channel(
        id: _channelId,
        name: 'Solo',
        channelType: 'stream',
        visibility: 'private',
        labels: const ['buzz.solo'],
        description: '',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        isMember: true,
        archivedAt: DateTime.utc(2025, 1, 2),
      );
      final messages = [
        _textMsg(
          id: 'tall',
          pubkey: 'alice',
          content: List.filled(120, 'A long answer line.').join('\n\n'),
          createdAt: 1100,
          extraTags: const [
            ['p', 'self'],
          ],
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          channel: solo,
          personalChat: true,
          signingPubkey: 'self',
          channelMessagesNotifier: _FakeMessagesNotifier(messages),
          readStateNotifier: readState,
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));

      expect(
        find.text('This conversation is archived and read-only on mobile.'),
        findsOneWidget,
      );
      // Opening a Solo chat reads it through its newest message, archived or
      // not.
      expect(readState.markedContexts, {_channelId: 1100});
      expect(tester.takeException(), isNull);
    });

    testWidgets('a tall row away from the bottom is read once it fills the '
        'screen', (tester) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'tall',
              pubkey: 'alice',
              content: List.filled(120, 'A long answer line.').join('\n\n'),
              createdAt: 1100,
              extraTags: const [
                ['p', 'self'],
              ],
            ),
            for (var i = 0; i < 3; i++)
              _textMsg(
                id: 'later$i',
                pubkey: 'alice',
                content: List.filled(40, 'Later line.').join('\n\n'),
                createdAt: 1200 + i,
              ),
          ],
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();
      readState.markedContexts.clear();

      final messageList = find.byKey(const ValueKey('channel-message-list'));
      tester
          .widget<ScrollablePositionedList>(messageList)
          .itemScrollController!
          .jumpTo(index: 3, alignment: -0.5);
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      final row = tester.getRect(
        find.byKey(const ValueKey('channel-message-group-tall')),
      );
      final screen = tester.getRect(messageList);
      expect(row.top, lessThan(screen.top));
      expect(row.bottom, greaterThan(screen.bottom));
      expect(readState.markedContexts, {'msg:tall': 1100});
    });

    testWidgets('a tall linked message is read when the jump leaves it cut '
        'off', (tester) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'tall',
              pubkey: 'alice',
              content: List.filled(120, 'A long answer line.').join('\n\n'),
              createdAt: 1100,
              extraTags: const [
                ['p', 'self'],
              ],
            ),
            for (var i = 0; i < 3; i++)
              _textMsg(
                id: 'later$i',
                pubkey: 'alice',
                content: List.filled(40, 'Later line.').join('\n\n'),
                createdAt: 1200 + i,
              ),
          ],
          initialMessageId: 'tall',
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      final row = tester.getRect(
        find.byKey(const ValueKey('channel-message-group-tall')),
      );
      final screen = tester.getRect(
        find.byKey(const ValueKey('channel-message-list')),
      );
      // The jump leaves the row's top above the screen, with later messages
      // below it, so it neither fits nor fills the screen.
      expect(row.top, lessThan(screen.top));
      expect(row.bottom, lessThan(screen.bottom));
      expect(readState.markedContexts, {'msg:tall': 1100});
    });

    testWidgets('hidden huddle end does not block bottom catch-up', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'represented-start',
              kind: EventKind.huddleStarted,
              createdAt: 900,
            ),
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'First',
              createdAt: 1100,
            ),
            _textMsg(
              id: 'msg2',
              pubkey: 'alice',
              content: 'Latest',
              createdAt: 1200,
            ),
            _huddleMsg(
              id: 'hidden-end',
              kind: EventKind.huddleEnded,
              createdAt: 1300,
            ),
          ],
          readStateNotifier: readState,
        ),
      );

      expect(tester.takeException(), isNull);
      await tester.pump();
      // Opening the channel does not read it; holding still at the bottom
      // does, without moving the channel mark.
      expect(readState.markedContexts, isEmpty);

      await tester.pump(const Duration(milliseconds: 300));

      expect(readState.markedContexts, {_channelId: 1200});
      expect(tester.takeException(), isNull);
    });

    testWidgets('reading the bottom ends a manual channel unread only', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
          forcedUnreadContexts: {_channelId: _channelId, 'msg:old': _channelId},
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'Latest',
              createdAt: 1200,
            ),
          ],
          readStateNotifier: readState,
        ),
      );
      await tester.pump();
      expect(readState.clearedForcedContexts, isEmpty);

      await tester.pump(const Duration(milliseconds: 300));

      // The catch-up covers the top-level message marked unread too.
      expect(readState.clearedForcedContexts, ['msg:old', _channelId]);
      expect(readState.markedContexts, {_channelId: 1200});
      expect(readState.state.isForcedUnread('msg:old'), isFalse);
    });

    testWidgets('a catch-up with no frontier progress still clears its marks', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1200},
          version: 0,
          forcedUnreadContexts: {'msg:old': _channelId},
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'Latest',
              createdAt: 1200,
            ),
          ],
          readStateNotifier: readState,
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));

      expect(readState.markedContexts, isEmpty);
      expect(readState.state.isForcedUnread('msg:old'), isFalse);
    });

    testWidgets('marking unread in place holds until the page returns', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'shown',
              pubkey: 'alice',
              content: 'Here',
              createdAt: 1200,
            ),
          ],
          readStateNotifier: readState,
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));

      readState.force('msg:shown');
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));
      // Still on screen since the last dwell: the action holds.
      expect(readState.state.isForcedUnread('msg:shown'), isTrue);

      for (final state in [
        AppLifecycleState.inactive,
        AppLifecycleState.hidden,
        AppLifecycleState.paused,
        AppLifecycleState.hidden,
        AppLifecycleState.inactive,
        AppLifecycleState.resumed,
      ]) {
        tester.binding.handleAppLifecycleStateChanged(state);
        await tester.pump();
      }
      await tester.pump(const Duration(milliseconds: 300));
      // Hidden, then back: displayed again, so it is read.
      expect(readState.state.isForcedUnread('msg:shown'), isFalse);
    });

    testWidgets(
      'Mark unread from the message sheet holds after it closes',
      (tester) async {
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {_channelId: 1200},
            version: 0,
          ),
        );
        final pane = ConversationPaneController();
        addTearDown(pane.dispose);
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _textMsg(
                id: threadIdRoot,
                pubkey: 'alice',
                content: 'Root',
                createdAt: 1000,
              ),
              _textMsg(
                id: threadIdR1,
                pubkey: 'bob',
                content: 'Answer',
                createdAt: 1100,
                extraTags: const [
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
            ],
            readStateNotifier: readState,
            // On iOS the sheet opens on the root navigator, over the pane.
            home: AdaptiveConversationPane(
              controller: pane,
              list: const SizedBox(),
            ),
          ),
        );
        pane.open(_channelId, (_) => ChannelDetailPage(channel: _testChannel));
        await tester.pumpAndSettle();

        Future<void> markUnread(Finder page, String text) async {
          await tester.longPress(
            find.descendant(of: page, matching: findRichText(text)),
          );
          await tester.pumpAndSettle();
          await tester.tap(find.text('Mark unread'));
          await tester.pumpAndSettle();
          await tester.pump(const Duration(milliseconds: 300));
        }

        await markUnread(find.byType(ChannelDetailPage), 'Root');
        expect(readState.state.isForcedUnread('msg:$threadIdRoot'), isTrue);

        await tester.tap(
          find.byKey(const ValueKey('thread-summary-$threadIdRoot')),
        );
        await tester.pumpAndSettle();
        await markUnread(find.byType(ThreadDetailPage), 'Answer');
        expect(readState.state.isForcedUnread('msg:$threadIdR1'), isTrue);
      },
      variant: TargetPlatformVariant({
        TargetPlatform.android,
        TargetPlatform.iOS,
      }),
    );

    testWidgets(
      'returning from full-screen Activity clears a mark on a displayed message',
      (tester) async {
        // Wide Android Home: Activity is a full-screen route that is not
        // opaque, so the conversation under it stays mounted and ticking.
        tester.view.devicePixelRatio = 1;
        tester.view.physicalSize = const Size(1000, 760);
        addTearDown(tester.view.resetDevicePixelRatio);
        addTearDown(tester.view.resetPhysicalSize);
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final inbox = _SeededInbox(const {});
        final readState = _SynchronousReadStateNotifier(
          ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {_channelId: now},
            version: 0,
          ),
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              for (var index = 0; index < 8; index++)
                _textMsg(
                  id: 'older$index',
                  pubkey: 'carol',
                  content: List.filled(8, 'Older message $index').join('\n\n'),
                  createdAt: now - 70 + index,
                ),
              _textMsg(
                id: 'shown',
                pubkey: 'alice',
                content: 'Back to this message',
                createdAt: now - 50,
                extraTags: const [
                  ['p', 'self'],
                ],
              ),
              for (var index = 0; index < 8; index++)
                _textMsg(
                  id: 'later$index',
                  pubkey: 'alice',
                  content: List.filled(8, 'Later message $index').join('\n\n'),
                  createdAt: now - 40 + index,
                ),
            ],
            readStateNotifier: readState,
            inboxLocalState: inbox,
            extraOverrides: [
              inboxItemsProvider.overrideWithValue(
                buildInboxItems([
                  FeedItem(
                    id: 'shown',
                    kind: 9,
                    pubkey: 'alice',
                    content: 'Back to this message',
                    createdAt: now - 50,
                    channelId: _channelId,
                    channelName: _testChannel.name,
                    tags: const [
                      ['p', 'self'],
                    ],
                    category: 'mention',
                  ),
                ]),
              ),
            ],
            home: HomePage(
              settingsPageBuilder: (_) => const SizedBox(),
              onAgents: (_) {},
              defaultAgentBuilder: (_) => const SizedBox(),
              openBestieConversation: (_, _, _) async {},
            ),
          ),
        );
        await tester.pumpAndSettle();
        ConversationPaneScope.maybeOf(
          tester.element(find.byType(ChannelsPage)),
        )!.open(_channelId, (_) => ChannelDetailPage(channel: _testChannel));
        await tester.pumpAndSettle();
        // Scrolled up, so catch-up at the live bottom can't clear the mark.
        tester
            .widget<ScrollablePositionedList>(
              find.byKey(const ValueKey('channel-message-list')),
            )
            .itemScrollController!
            .jumpTo(index: 8, alignment: 0.55);
        await tester.pumpAndSettle();
        await tester.pump(const Duration(milliseconds: 300));
        final row = find.descendant(
          of: find.byType(ChannelDetailPage),
          matching: findRichText('Back to this message'),
        );
        expect(row.hitTestable(), findsOneWidget);

        await tester.tap(find.byTooltip('Activity'));
        await tester.pumpAndSettle();
        await tester.longPress(find.byKey(const ValueKey('inbox-row-shown')));
        await tester.pumpAndSettle();
        await tester.tap(
          find.descendant(
            of: find.byType(BottomSheet),
            matching: find.text('Mark unread'),
          ),
        );
        await tester.pumpAndSettle();
        expect(inbox.state.unreadBaselines, contains('shown'));

        Navigator.of(tester.element(find.byType(ActivityPage))).pop();
        await tester.pumpAndSettle();
        await tester.pump(const Duration(milliseconds: 300));
        expect(row.hitTestable(), findsOneWidget);
        // Displayed again after the trip, so the mark ends.
        expect(inbox.state.unreadBaselines, isNot(contains('shown')));
        expect(find.byTooltip('Activity, unread items'), findsNothing);
      },
      variant: const TargetPlatformVariant({TargetPlatform.android}),
    );

    testWidgets('displaying a message ends its Inbox mark unread', (
      tester,
    ) async {
      final inbox = _SeededInbox({'shown': 1000, 'elsewhere': 1000});
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'shown',
              pubkey: 'alice',
              content: 'Here',
              createdAt: 1200,
            ),
          ],
          readStateNotifier: _SynchronousReadStateNotifier(
            const ReadStateState(
              isReady: true,
              pubkey: 'self',
              contexts: {_channelId: 1200},
              version: 0,
            ),
          ),
          inboxLocalState: inbox,
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));

      expect(inbox.state.unreadBaselines, {'elsewhere': 1000});
    });

    testWidgets('displaying a message ends its device-local mark unread', (
      tester,
    ) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
          forcedUnreadContexts: {
            'msg:shown': _channelId,
            'msg:old': _channelId,
          },
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'shown',
              pubkey: 'alice',
              content: 'Marked unread elsewhere',
              createdAt: 1200,
            ),
          ],
          readStateNotifier: readState,
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));

      // The displayed row goes back to read, and the catch-up covers the rest.
      expect(readState.clearedForcedContexts, ['msg:shown', 'msg:old']);
      expect(readState.state.isForcedUnread('msg:shown'), isFalse);
      expect(readState.state.isForcedUnread('msg:old'), isFalse);
      expect(readState.markedContexts, {_channelId: 1200});
    });

    testWidgets('opening a DM reads the whole DM', (tester) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final dmChannel = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: 'Direct message',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'First',
              createdAt: 1100,
            ),
            _textMsg(
              id: 'reply1',
              pubkey: 'alice',
              content: 'Newest reply',
              createdAt: 1300,
              extraTags: const [
                ['e', 'msg1', '', 'reply'],
              ],
            ),
          ],
          channel: dmChannel,
          relaySessionNotifier: PresenceTestRelay()..emptySnapshots = true,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          readStateNotifier: readState,
        ),
      );
      await tester.pump();

      // No dwell needed: opening the DM reads through its newest message,
      // replies included.
      expect(readState.markedContexts[_channelId], 1300);
    });

    testWidgets('opening a Solo chat reads the whole chat', (tester) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final solo = Channel(
        id: _channelId,
        name: 'Solo chat',
        channelType: 'stream',
        visibility: 'private',
        description: '',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        isMember: true,
      );
      final messages = [
        // An agent message that addresses the reader is not covered by the
        // bottom catch-up mark, and it sits above the viewport.
        _textMsg(
          id: 'addressed',
          pubkey: 'agent',
          content: 'Here is the walkthrough',
          createdAt: 1100,
          extraTags: const [
            ['p', 'self'],
          ],
        ),
        _textMsg(
          id: 'tall',
          pubkey: 'agent',
          content: List.filled(120, 'A long update line.').join('\n\n'),
          createdAt: 1300,
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          channel: solo,
          personalChat: true,
          signingPubkey: 'self',
          channelMessagesNotifier: _FakeMessagesNotifier(messages),
          readStateNotifier: readState,
        ),
      );
      await tester.pump();

      // No dwell or scrolling needed: opening the Solo chat reads through its
      // newest message, which covers the addressed message off screen.
      expect(readState.markedContexts[_channelId], 1300);
      expect(
        isMessageUnread(
          readState.state,
          channelId: _channelId,
          messageId: 'addressed',
          createdAt: 1100,
        ),
        isFalse,
      );
    });

    for (final covered in ['a sheet', 'the app switcher']) {
      testWidgets('a DM behind $covered reads a new reply only '
          'when shown again', (tester) async {
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {},
            version: 0,
          ),
        );
        final first = _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'First',
          createdAt: 1100,
        );
        final messages = _FakeMessagesNotifier([first]);
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messages,
            channel: Channel(
              id: _channelId,
              name: 'DM',
              channelType: 'dm',
              visibility: 'private',
              description: 'Direct message',
              createdBy: 'self',
              createdAt: DateTime(2025),
              memberCount: 2,
              participants: const ['Self', 'Alice'],
              participantPubkeys: const ['self', 'alice'],
              isMember: true,
            ),
            relaySessionNotifier: PresenceTestRelay()..emptySnapshots = true,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
            readStateNotifier: readState,
          ),
        );
        await tester.pump();
        expect(readState.markedContexts[_channelId], 1100);

        if (covered == 'a sheet') {
          // A sheet keeps the page on screen, so its providers stay live.
          unawaited(
            showModalBottomSheet<void>(
              context: tester.element(find.byType(ChannelDetailPage)),
              builder: (_) => const Text('Cover'),
            ),
          );
          await tester.pumpAndSettle();
        } else {
          // Inactive, unlike paused, still draws frames.
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.inactive,
          );
          await tester.pump();
        }
        messages.setMessages([
          first,
          _textMsg(
            id: 'reply1',
            pubkey: 'alice',
            content: 'Unseen reply',
            createdAt: 1300,
            extraTags: const [
              ['e', 'msg1', '', 'reply'],
            ],
          ),
        ]);
        await tester.pump();
        await tester.pump();

        // The reply loaded while the DM was covered, so it stays unread.
        expect(readState.markedContexts[_channelId], 1100);

        if (covered == 'a sheet') {
          Navigator.of(tester.element(find.text('Cover'))).pop();
          await tester.pumpAndSettle();
        } else {
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.resumed,
          );
          await tester.pump();
          await tester.pump();
        }

        // Shown again, the DM reads through the reply.
        expect(readState.markedContexts[_channelId], 1300);
      });
    }

    testWidgets('reading away from the bottom marks only visible rows', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final messages = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'm$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          initialMessageId: 'm5',
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      final marked = readState.markedContexts;
      expect(marked['msg:m5'], 1005);
      expect(marked.keys.where((key) => !key.startsWith('msg:')), isEmpty);
      // Rows below the viewport are not read.
      expect(marked, isNot(contains('msg:m30')));
      expect(marked, isNot(contains('msg:m39')));
    });

    testWidgets('reading a thread tail writes the thread catch-up mark', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 3; i++)
          _textMsg(
            id: 'reply$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          threadReplies: {threadIdRoot: replies},
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));
      expect(readState.markedContexts, {_channelId: 1000});
      readState.markedContexts.clear();

      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: formatTimeline([root]).single,
            allMessages: formatTimeline([root, ...replies]),
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      // A catch-up mark reads the thread. Each visible reply keeps its own
      // mark too, as in `buzz-app`: the thread mark reads a reply only while
      // its root is loaded. The covered channel page does not read meanwhile.
      expect(readState.markedContexts, {
        threadContextKey(threadIdRoot): 1102,
        'msg:reply0': 1100,
        'msg:reply1': 1101,
        'msg:reply2': 1102,
      });
    });

    testWidgets('a thread opened directly reads its head', (tester) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      // A mention: no catch-up mark reads it, so only its own mark does.
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root for @self',
        createdAt: 1000,
        extraTags: const [
          ['p', 'self'],
        ],
      );
      final reply = _textMsg(
        id: 'reply0',
        pubkey: 'bob',
        content: 'Reply 0',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, reply],
          threadReplies: {
            threadIdRoot: [reply],
          },
          initialThreadRootId: threadIdRoot,
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      expect(find.byType(ThreadDetailPage), findsOneWidget);
      expect(readState.markedContexts['msg:$threadIdRoot'], 1000);
      expect(readState.markedContexts[threadContextKey(threadIdRoot)], 1100);
    });

    testWidgets('a thread with no replies reads its head', (tester) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root for @self',
        createdAt: 1000,
        extraTags: const [
          ['p', 'self'],
        ],
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          threadReplies: const {threadIdRoot: []},
          readStateNotifier: readState,
          home: ThreadDetailPage(
            threadHead: formatTimeline([root]).single,
            allMessages: formatTimeline([root]),
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      expect(readState.markedContexts, {'msg:$threadIdRoot': 1000});
    });

    testWidgets('a tall linked thread reply is read when the jump leaves it '
        'cut off', (tester) async {
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'self',
        content: 'Question',
        createdAt: 1000,
      );
      final tall = _textMsg(
        id: threadIdReplyZero,
        pubkey: 'alice',
        content: List.filled(120, 'A long answer line.').join('\n\n'),
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
          ['p', 'self'],
        ],
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, tall],
          threadReplies: {
            threadIdRoot: [tall],
          },
          readStateNotifier: readState,
          home: ThreadDetailPage(
            threadHead: formatTimeline([root]).single,
            allMessages: formatTimeline([root, tall]),
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
            initialMessageId: threadIdReplyZero,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.pump(const Duration(milliseconds: 300));

      final row = tester.getRect(
        find.byKey(const ValueKey('thread-message-group-$threadIdReplyZero')),
      );
      final screen = tester.getRect(
        find.byKey(const ValueKey('thread-message-list')),
      );
      // The jump leaves the reply's bottom below the screen, and its top
      // well inside it, so it neither fits nor fills the screen.
      expect(row.top, greaterThan(screen.top));
      expect(row.bottom, greaterThan(screen.bottom));
      expect(readState.markedContexts['msg:$threadIdReplyZero'], 1100);
    });

    group('tall thread replies', () {
      Future<_SynchronousReadStateNotifier> openThread(
        WidgetTester tester,
        List<NostrEvent> replies,
      ) async {
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {},
            version: 0,
          ),
        );
        final root = _textMsg(
          id: threadIdRoot,
          pubkey: 'self',
          content: 'Question',
          createdAt: 1000,
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [root, ...replies],
            threadReplies: {threadIdRoot: replies},
            readStateNotifier: readState,
            home: ThreadDetailPage(
              threadHead: formatTimeline([root]).single,
              allMessages: formatTimeline([root, ...replies]),
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.pump(const Duration(milliseconds: 300));
        return readState;
      }

      NostrEvent reply(String id, int createdAt, String content) => _textMsg(
        id: id,
        pubkey: 'alice',
        content: content,
        createdAt: createdAt,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
          ['p', 'self'],
        ],
      );

      final tallContent = List.filled(120, 'A long answer line.').join('\n\n');

      Rect rowOf(WidgetTester tester, String id) =>
          tester.getRect(find.byKey(ValueKey('thread-message-group-$id')));
      Rect screenOf(WidgetTester tester) =>
          tester.getRect(find.byKey(const ValueKey('thread-message-list')));

      testWidgets('the last reply is read at the end of the thread', (
        tester,
      ) async {
        final readState = await openThread(tester, [
          reply(threadIdReplyZero, 1100, tallContent),
        ]);
        await tester.fling(
          find.byKey(const ValueKey('thread-message-list')),
          const Offset(0, -20000),
          4000,
        );
        await tester.pumpAndSettle();
        await tester.pump(const Duration(milliseconds: 300));

        // Resting at the end, its top is off screen, so it never fits or
        // fills the screen.
        final row = rowOf(tester, threadIdReplyZero);
        expect(row.top, lessThan(screenOf(tester).top));
        expect(row.bottom, lessThan(screenOf(tester).bottom));
        expect(readState.markedContexts['msg:$threadIdReplyZero'], 1100);
      });

      testWidgets('an earlier reply is read once it fills the screen', (
        tester,
      ) async {
        final later = indexedThreadId('reply-1');
        final readState = await openThread(tester, [
          reply(threadIdReplyZero, 1100, tallContent),
          reply(later, 1200, 'Short follow-up'),
        ]);
        final screen = screenOf(tester);
        // The thread opens at its end: the tall reply's top is cut off, so
        // it is not read yet.
        var row = rowOf(tester, threadIdReplyZero);
        expect(row.top, lessThan(screen.top));
        expect(row.bottom, lessThan(screen.bottom));
        expect(
          readState.markedContexts,
          isNot(contains('msg:$threadIdReplyZero')),
        );

        await tester.drag(
          find.byKey(const ValueKey('thread-message-list')),
          Offset(0, screen.bottom - row.bottom + screen.height / 2),
        );
        await tester.pumpAndSettle();
        await tester.pump(const Duration(milliseconds: 300));

        row = rowOf(tester, threadIdReplyZero);
        expect(row.top, lessThan(screen.top));
        expect(row.bottom, greaterThan(screen.bottom));
        expect(readState.markedContexts['msg:$threadIdReplyZero'], 1100);
      });
    });

    testWidgets('rows under the Android keyboard are not read in history', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        tester.view.viewPadding = const FakeViewPadding(bottom: 24);
        addTearDown(tester.view.reset);
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {},
            version: 0,
          ),
        );
        final messages = [
          for (var i = 0; i < 40; i++)
            _textMsg(
              id: 'm$i',
              pubkey: 'alice',
              content: 'Message $i',
              createdAt: 1000 + i,
              extraTags: const [
                ['p', 'self'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: messages,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
            readStateNotifier: readState,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.text('Message'));
        await tester.pump();
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pump();
        await tester.pump(androidImeMetricsSettleDelay);
        await tester.pumpAndSettle();

        // Leave the latest message, then stop with history rows under the
        // keyboard.
        final messageList = find.byKey(const ValueKey('channel-message-list'));
        final messageListElement = tester.element(messageList);
        UserScrollNotification(
          metrics: FixedScrollMetrics(
            minScrollExtent: 0,
            maxScrollExtent: 100,
            pixels: 0,
            viewportDimension: 100,
            axisDirection: AxisDirection.down,
            devicePixelRatio: 1,
          ),
          context: messageListElement,
          direction: ScrollDirection.reverse,
        ).dispatch(messageListElement);
        // Settling can already complete the read dwell, and the opening
        // catch-up covers every row; record the whole jump.
        readState.forgetMarks();
        tester
            .widget<ScrollablePositionedList>(messageList)
            .itemScrollController!
            .jumpTo(index: 20);
        await tester.pumpAndSettle();
        await tester.pump(const Duration(milliseconds: 300));

        final textField = tester.widget<TextField>(find.byType(TextField));
        expect(textField.focusNode?.hasFocus, isTrue);
        final coveredTop = tester
            .getTopLeft(find.byKey(const ValueKey('channel-composer-dock')))
            .dy;
        final marked = readState.markedContexts.keys.toSet();
        var hiddenRows = 0;
        for (var i = 0; i < 40; i++) {
          final row = find.byKey(ValueKey('channel-message-group-m$i'));
          if (row.evaluate().isEmpty) continue;
          final hidden = tester.getTopLeft(row).dy >= coveredTop;
          if (hidden) {
            hiddenRows++;
            expect(marked, isNot(contains('msg:m$i')), reason: 'm$i');
          }
          if (marked.contains('msg:m$i')) {
            // The reading edge allows 1% of the list height.
            expect(
              tester.getBottomLeft(row).dy,
              lessThanOrEqualTo(coveredTop + 10),
              reason: 'm$i',
            );
          }
        }
        // Rows sit under the keyboard, and rows above it are read.
        expect(hiddenRows, greaterThan(0));
        expect(marked, isNotEmpty);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets(
      'a thread tail behind the Android keyboard is not read at the bottom',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        try {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          tester.view.viewPadding = const FakeViewPadding(bottom: 24);
          tester.view.viewInsets = const FakeViewPadding(bottom: 300);
          addTearDown(tester.view.reset);
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.inactive,
          );
          addTearDown(
            () => tester.binding.handleAppLifecycleStateChanged(
              AppLifecycleState.resumed,
            ),
          );
          final readState = _SynchronousReadStateNotifier(
            const ReadStateState(
              isReady: true,
              pubkey: 'self',
              contexts: {},
              version: 0,
            ),
          );
          final root = _textMsg(
            id: threadIdRoot,
            pubkey: 'self',
            content: 'Outer root',
            createdAt: 1000,
          );
          final branch = _textMsg(
            id: threadIdReplyZero,
            pubkey: 'self',
            content: 'Branch head',
            createdAt: 1001,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          );
          final replies = [
            for (var i = 0; i < 20; i++)
              _textMsg(
                id: indexedThreadId('hidden-tail-$i'),
                pubkey: 'alice',
                content: 'Nested reply $i',
                createdAt: 1100 + i,
                extraTags: const [
                  ['e', threadIdRoot, '', 'root'],
                  ['e', threadIdReplyZero, '', 'reply'],
                  ['p', 'self'],
                ],
              ),
          ];
          await tester.pumpWidget(
            _buildTestable(
              messages: [root, branch, ...replies],
              threadReplies: {
                threadIdRoot: [branch, ...replies],
              },
              readStateNotifier: readState,
              home: ThreadDetailPage(
                threadHead: formatTimeline([branch]).single,
                allMessages: formatTimeline([root, branch, ...replies]),
                channelId: _channelId,
                currentPubkey: 'self',
                isMember: true,
                isArchived: false,
                initialMessageId: replies.first.id,
              ),
            ),
          );
          await tester.pumpAndSettle();
          final list = find.byKey(const ValueKey('thread-message-list'));
          final lifecycle = tester.widget<KeyboardDismissOnDrag>(
            find.byType(KeyboardDismissOnDrag),
          );
          lifecycle.onUserScrollStart!();
          tester
              .widget<ScrollablePositionedList>(list)
              .itemScrollController!
              .jumpTo(index: replies.length, alignment: 0.8);
          await tester.pumpAndSettle();
          lifecycle.onUserScrollEnd!();
          await tester.pumpAndSettle();
          final tail = find.byKey(
            ValueKey('thread-message-group-${replies.last.id}'),
          );
          final row = tester.getRect(tail);
          final coveredTop = tester
              .getTopLeft(find.byKey(const ValueKey('thread-composer-dock')))
              .dy;
          expect(
            row.top,
            greaterThan(coveredTop),
            reason: 'No part of the reply is in the reading area.',
          );
          expect(row.bottom, lessThan(tester.getRect(list).bottom));
          expect(readState.markedContexts, isEmpty);
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.resumed,
          );
          await tester.pump();
          await tester.pump(const Duration(milliseconds: 350));
          expect(
            readState.markedContexts,
            isNot(contains('msg:${replies.last.id}')),
          );
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.resumed,
          );
        }
      },
    );

    testWidgets('thread rows under the Android keyboard are not read', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      try {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        tester.view.viewPadding = const FakeViewPadding(bottom: 24);
        addTearDown(tester.view.reset);
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {},
            version: 0,
          ),
        );
        final root = _textMsg(
          id: threadIdRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 40; i++)
            _textMsg(
              id: 'reply$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: [root],
            threadReplies: {threadIdRoot: replies},
            readStateNotifier: readState,
            home: ThreadDetailPage(
              threadHead: formatTimeline([root]).single,
              allMessages: formatTimeline([root, ...replies]),
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        // Scroll into history, open the keyboard, then scroll toward newer
        // replies without reaching the tail. An upward drag keeps the
        // keyboard open.
        final messageList = find.byKey(const ValueKey('thread-message-list'));
        await tester.drag(messageList, const Offset(0, 600));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Reply in thread…').hitTestable());
        await tester.pumpAndSettle();
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pump();
        await tester.pump(androidImeMetricsSettleDelay);
        await tester.pumpAndSettle();
        await tester.drag(messageList, const Offset(0, -150));
        await tester.pumpAndSettle();
        readState.markedContexts.clear();
        await tester.pump(const Duration(milliseconds: 300));

        final textField = tester.widget<TextField>(find.byType(TextField));
        expect(textField.focusNode?.hasFocus, isTrue);
        final coveredTop = tester
            .getTopLeft(find.byKey(const ValueKey('thread-composer-dock')))
            .dy;
        final marked = readState.markedContexts.keys.toSet();
        expect(marked, isNot(contains(threadContextKey(threadIdRoot))));
        var hiddenRows = 0;
        for (var i = 0; i < 40; i++) {
          final row = find.byKey(ValueKey('thread-message-group-reply$i'));
          if (row.evaluate().isEmpty) continue;
          if (tester.getTopLeft(row).dy >= coveredTop) {
            hiddenRows++;
            expect(marked, isNot(contains('msg:reply$i')), reason: 'reply$i');
          }
          if (marked.contains('msg:reply$i')) {
            // The reading edge allows 1% of the list height.
            expect(
              tester.getBottomLeft(row).dy,
              lessThanOrEqualTo(coveredTop + 10),
              reason: 'reply$i',
            );
          }
        }
        // Replies sit under the keyboard. Replies above it were read
        // before the keyboard opened, so they need no new marks.
        expect(hiddenRows, greaterThan(0));
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets('shows forum posts view for forum channels', (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      final forumChannel = Channel(
        id: _channelId,
        name: 'design-forum',
        channelType: 'forum',
        visibility: 'open',
        description: 'Talk through design changes',
        createdBy: 'abc123',
        createdAt: DateTime(2025),
        memberCount: 5,
        isMember: true,
      );

      await tester.pumpWidget(
        _buildTestable(messages: const [], channel: forumChannel),
      );
      // Allow the forum posts future provider to settle. It will error
      // because the stub relay has no real backend, but the ForumPostsView
      // should still render (showing an error or loading state).
      await tester.pump(const Duration(seconds: 1));

      // The old placeholder text should be gone.
      expect(find.text('Forum threads are not on mobile yet'), findsNothing);
      // The compose bar for stream messages should not appear.
      expect(find.text('Message'), findsNothing);
      final scaffold = tester.widget<FrostedScaffold>(
        find.byType(FrostedScaffold).first,
      );
      expect(scaffold.resizeToAvoidBottomInset, isTrue);
      final forum = tester.widget<ForumPostsView>(find.byType(ForumPostsView));
      expect(
        forum.headerHeight,
        frostedAppBarHeight(
          tester.element(find.byType(ForumPostsView)),
          titleContentHeight: scaffold.appBar.titleContentHeight,
          alignWithStatusRegion: true,
        ),
      );
      expect(scaffold.appBar.titleContentHeight, greaterThanOrEqualTo(104));
      await tester.pumpWidget(const SizedBox());
      debugDefaultTargetPlatformOverride = null;
    });

    testWidgets('renders video attachments from imeta tags in the timeline', (
      tester,
    ) async {
      const videoUrl = 'https://example.com/media/clip.mp4';

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'video-1',
              pubkey: 'alice',
              content: '![video]($videoUrl)',
              extraTags: const [
                [
                  'imeta',
                  'url https://example.com/media/clip.mp4',
                  'm video/mp4',
                  'image https://example.com/media/poster.jpg',
                ],
              ],
            ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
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
    });

    testWidgets(
      'channel details combines people and agents in one member list',
      (tester) async {
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            members: [
              ChannelMember(
                pubkey: 'self',
                role: 'owner',
                joinedAt: DateTime(2025),
                displayName: 'Self',
              ),
              ChannelMember(
                pubkey: 'alice',
                role: 'member',
                joinedAt: DateTime(2025),
                displayName: 'Alice',
              ),
              ChannelMember(
                pubkey: 'agent',
                role: 'bot',
                joinedAt: DateTime(2025),
                displayName: 'Agent',
              ),
            ],
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(
          find.byKey(const ValueKey('channel-header-settings-trigger')),
        );
        await tester.pumpAndSettle();
        await _scrollDetailsTo(
          tester,
          find.byKey(const ValueKey('channel-details-member-alice')),
        );
        expect(find.text('3 members'), findsOneWidget);
        expect(find.text('You · Owner', findRichText: true), findsOneWidget);
        expect(find.text('Alice · Member', findRichText: true), findsOneWidget);
        expect(find.text('Agent · Agent', findRichText: true), findsOneWidget);
        expect(find.text('Member'), findsNothing);
        expect(find.text('Owner'), findsNothing);
        expect(find.text('People · 2'), findsNothing);
        expect(find.text('Agents · 1'), findsNothing);
        expect(find.text('PEOPLE — 2'), findsNothing);
        expect(find.text('BOTS — 1'), findsNothing);

        final aliceRow = find.byKey(
          const ValueKey('channel-details-member-alice'),
        );
        final aliceText = tester.widget<Text>(
          find.descendant(
            of: aliceRow,
            matching: find.byWidgetPredicate(
              (widget) =>
                  widget is Text &&
                  widget.textSpan?.toPlainText() == 'Alice · Member',
            ),
          ),
        );
        final aliceSpans = (aliceText.textSpan! as TextSpan).children!;
        expect(
          aliceSpans.last.style?.fontSize,
          AppTheme.light().textTheme.bodySmall?.fontSize,
        );
        expect(
          tester
              .widget<AvatarImage>(
                find.descendant(
                  of: aliceRow,
                  matching: find.byType(AvatarImage),
                ),
              )
              .radius,
          Grid.md / 2,
        );
        expect(
          find.descendant(
            of: aliceRow,
            matching: find.byIcon(BuzzIcons.chevronRight),
          ),
          findsOneWidget,
        );
        expect(tester.getSize(aliceRow).height, Grid.md + (Grid.xs * 2));

        final avatarCenter = tester
            .getCenter(
              find.descendant(of: aliceRow, matching: find.byType(AvatarImage)),
            )
            .dx;
        await _scrollDetailsTo(tester, find.text('Star'));
        expect(
          tester
              .getCenter(
                find.descendant(
                  of: find.byKey(const ValueKey('channel-details-star-action')),
                  matching: find.byIcon(BuzzIcons.star),
                ),
              )
              .dx,
          avatarCenter,
        );
        await _scrollDetailsTo(tester, aliceRow);
        await tester.tap(aliceRow);
        await tester.pumpAndSettle();
        expect(find.byType(UserProfileSheet), findsOneWidget);
      },
    );

    testWidgets('hides Add members while the authoritative roster is loading', (
      tester,
    ) async {
      final members = Completer<List<ChannelMember>>();
      await tester.pumpWidget(
        _buildTestable(messages: const [], loadMembers: () => members.future),
      );
      await tester.pump();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pump(const Duration(milliseconds: 500));

      expect(
        find.byKey(const ValueKey('channel-details-add-members-row')),
        findsNothing,
      );

      members.complete([
        ChannelMember(pubkey: 'self', role: 'owner', joinedAt: DateTime(2025)),
      ]);
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-add-members-row')),
      );
      expect(
        find.byKey(const ValueKey('channel-details-add-members-row')),
        findsOneWidget,
      );
    });

    testWidgets('hides Add members when the authoritative roster fails', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          loadMembers: () => Future<List<ChannelMember>>.error('failed'),
        ),
      );
      await tester.pump();
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-members-card')),
      );

      expect(
        find.byKey(const ValueKey('channel-details-add-members-row')),
        findsNothing,
      );
      expect(find.text('Members unavailable'), findsOneWidget);
    });

    testWidgets('small channel shows all members without a See all row', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
              displayName: 'Self',
            ),
            ChannelMember(
              pubkey: 'alice',
              role: 'member',
              joinedAt: DateTime(2025),
              displayName: 'Alice',
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-member-alice')),
      );
      final addRow = find.byKey(
        const ValueKey('channel-details-add-members-row'),
      );
      final memberRow = find.byKey(
        const ValueKey('channel-details-member-self'),
      );
      final seeAllRow = find.byKey(
        const ValueKey('channel-details-members-row'),
      );
      expect(addRow, findsOneWidget);
      expect(memberRow, findsOneWidget);
      expect(seeAllRow, findsNothing);
      await tester.tap(
        find.byKey(const ValueKey('channel-details-member-alice')),
      );
      await tester.pumpAndSettle();
      expect(find.byType(UserProfileSheet), findsOneWidget);
      expect(find.text('Make conversation admin'), findsOneWidget);
      expect(find.text('Remove from conversation'), findsOneWidget);
      Navigator.of(tester.element(find.byType(UserProfileSheet))).pop();
      await tester.pumpAndSettle();
      expect(
        tester.widget<Text>(find.text('Add members')).style,
        sheetActionTextStyle.copyWith(
          color: tester.element(addRow).colors.onSurface,
        ),
      );
      expect(
        tester.getTopLeft(addRow).dy,
        lessThan(tester.getTopLeft(memberRow).dy),
      );
    });

    testWidgets('action tiles expose button and enabled semantics', (
      tester,
    ) async {
      await tester.pumpWidget(_buildTestable(messages: const []));
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();

      final readSemantics = tester.getSemantics(
        find.byKey(const ValueKey('channel-details-read-action')),
      );
      expect(readSemantics.label, 'Mark unread');
      expect(readSemantics.flagsCollection.isButton, isTrue);
      expect(
        readSemantics.flagsCollection.isEnabled.toString(),
        'Tristate.isTrue',
      );
      expect(
        readSemantics.getSemanticsData().hasAction(SemanticsAction.tap),
        isTrue,
      );

      expect(
        tester
            .getSemantics(find.text('Edit'))
            .getSemanticsData()
            .hasAction(SemanticsAction.tap),
        isTrue,
      );
    });

    testWidgets(
      'star and mute actions update their visible state immediately',
      (tester) async {
        await tester.pumpWidget(_buildTestable(messages: const []));
        await tester.pumpAndSettle();

        await tester.tap(
          find.byKey(const ValueKey('channel-header-settings-trigger')),
        );
        await tester.pumpAndSettle();

        final pinAction = find.byKey(
          const ValueKey('channel-details-pin-action'),
        );
        final muteAction = find.byKey(
          const ValueKey('channel-details-mute-action'),
        );
        expect(find.text('Pin'), findsOneWidget);
        expect(find.byIcon(BuzzIcons.pinned), findsOneWidget);
        expect(find.text('Mute'), findsOneWidget);
        expect(find.byIcon(BuzzIcons.bellOff), findsOneWidget);

        await Scrollable.ensureVisible(
          tester.element(pinAction),
          alignment: 0.5,
        );
        await tester.pumpAndSettle();
        await tester.tap(pinAction);
        await tester.pump();

        expect(find.text('Unpin'), findsOneWidget);
        await Scrollable.ensureVisible(
          tester.element(find.text('Star')),
          alignment: 0.5,
        );
        await tester.pumpAndSettle();
        await tester.tap(find.text('Star'));
        await tester.pump();
        expect(find.text('Unstar'), findsOneWidget);
        expect(find.text('Unpin'), findsOneWidget);
        expect(find.byIcon(BuzzIcons.pinnedOff), findsOneWidget);

        await Scrollable.ensureVisible(
          tester.element(muteAction),
          alignment: 0.5,
        );
        await tester.pumpAndSettle();
        await tester.tap(muteAction);
        await tester.pump();

        expect(find.text('Unmute'), findsOneWidget);
        final activeBell = tester.widget<Icon>(find.byIcon(BuzzIcons.bell));
        expect(activeBell.color, AppTheme.light().colorScheme.primary);

        await Scrollable.ensureVisible(
          tester.element(pinAction),
          alignment: 0.5,
        );
        await tester.pumpAndSettle();
        await tester.tap(pinAction);
        await Scrollable.ensureVisible(
          tester.element(muteAction),
          alignment: 0.5,
        );
        await tester.pumpAndSettle();
        await tester.tap(muteAction);
        await tester.pump();

        expect(find.text('Pin'), findsOneWidget);
        expect(find.text('Mute'), findsOneWidget);
        expect(find.byIcon(BuzzIcons.pinned), findsOneWidget);
        expect(find.byIcon(BuzzIcons.bellOff), findsOneWidget);
      },
    );

    testWidgets('action tiles grow together for large text on a narrow page', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(320, 640);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          textScaler: const TextScaler.linear(3),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();

      final readAction = find.byKey(
        const ValueKey('channel-details-read-action'),
      );
      final muteAction = find.byKey(
        const ValueKey('channel-details-mute-action'),
      );
      expect(tester.getSize(readAction).height, greaterThan(84));
      expect(
        tester.getSize(readAction).height,
        tester.getSize(muteAction).height,
      );
      expect(tester.takeException(), isNull);
    });

    testWidgets('previews archived members after live ones, marked', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          archived: {'alice'},
          members: [
            for (final (key, role, name) in [
              ('self', 'owner', 'Self'),
              ('alice', 'member', 'Alice'),
              ('agent', 'bot', 'Agent'),
              ('bob', 'member', 'Bob'),
            ])
              ChannelMember(
                pubkey: key,
                role: role,
                joinedAt: DateTime(2025),
                displayName: name,
              ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-members-card')),
      );

      final rows = [
        // People, agents, then archived Alice, as in the members sheet.
        for (final key in ['self', 'bob', 'agent', 'alice'])
          find.byKey(ValueKey('channel-details-member-$key')),
      ];
      final tops = [for (final row in rows) tester.getTopLeft(row).dy];
      expect(tops, orderedEquals([...tops]..sort()));
      expect(
        find.descendant(
          of: rows[3],
          matching: find.textContaining(
            'Archived \u00b7 Member',
            findRichText: true,
          ),
        ),
        findsOne,
      );
      expect(
        find.descendant(
          of: rows[1],
          matching: find.textContaining('Archived', findRichText: true),
        ),
        findsNothing,
      );
    });

    testWidgets('previews five members before an icon-free See all row', (
      tester,
    ) async {
      // Valid fixture keys whose npub encodings were verified against the
      // NIP-19 codec independently of the code under test.
      const a11ce =
          'a11ce00000000000000000000000000000000000000000000000000000000000';
      const carol =
          'c010100000000000000000000000000000000000000000000000000000000000';
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          users: {
            carol: const UserProfile(pubkey: carol, displayName: 'Carol'),
          },
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: a11ce,
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: carol,
              role: 'member',
              joinedAt: DateTime(2025),
              displayName: 'Carol',
            ),
            for (var index = 0; index < 3; index++)
              ChannelMember(
                pubkey: 'member-$index',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2025),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-members-card')),
      );

      final previews = find.byWidgetPredicate((widget) {
        final key = widget.key;
        return key is ValueKey<String> &&
            key.value.startsWith('channel-details-member-');
      });
      expect(previews, findsNWidgets(5));
      expect(find.text('See all'), findsOneWidget);
      final seeAllRow = find.byKey(
        const ValueKey('channel-details-members-row'),
      );
      expect(seeAllRow, findsOneWidget);
      expect(
        tester.widget<Text>(find.text('See all')).style,
        sheetActionTextStyle.copyWith(
          color: tester.element(seeAllRow).colors.onSurface,
        ),
      );
      expect(
        find.descendant(of: seeAllRow, matching: find.text('7 members')),
        findsNothing,
      );
      expect(
        find.descendant(of: seeAllRow, matching: find.byIcon(BuzzIcons.users)),
        findsNothing,
      );
      final firstMemberRow = previews.first;
      final firstMemberTitle = find.descendant(
        of: firstMemberRow,
        matching: find.byWidgetPredicate(
          (widget) => widget is Text && widget.textSpan != null,
        ),
      );
      expect(
        tester.getTopLeft(find.text('See all')).dx,
        closeTo(tester.getTopLeft(firstMemberTitle).dx, 0.1),
      );
      expect(tester.getSize(seeAllRow).height, Grid.md + (Grid.xs * 2));

      // Identity display in the preview rows: unnamed members keep distinct
      // hex-keyed avatar initials (the compact-npub label would render `N`
      // for everyone), while self and named rows keep their label initials.
      final unnamedRow = find.byKey(ValueKey('channel-details-member-$a11ce'));
      expect(
        find.descendant(
          of: unnamedRow,
          matching: find.textContaining(shortPubkey(a11ce)),
        ),
        findsOneWidget,
      );
      expect(_previewRowAvatarInitial(tester, a11ce), 'A');
      final namedRow = find.byKey(ValueKey('channel-details-member-$carol'));
      expect(
        find.descendant(of: namedRow, matching: find.textContaining('Carol')),
        findsOneWidget,
      );
      expect(_previewRowAvatarInitial(tester, carol), 'C');
      final selfRow = find.byKey(const ValueKey('channel-details-member-self'));
      expect(
        find.descendant(of: selfRow, matching: find.textContaining('You')),
        findsOneWidget,
      );
      expect(_previewRowAvatarInitial(tester, 'self'), 'Y');

      await Scrollable.ensureVisible(tester.element(seeAllRow), alignment: 0.5);
      await tester.pumpAndSettle();
      await tester.tap(seeAllRow);
      await tester.pumpAndSettle();
      // Verify each group when it enters the lazy sheet viewport.
      expect(find.text('People · 6'), findsOneWidget);
      await tester.drag(
        find.byKey(const ValueKey('members-sheet-list')),
        const Offset(0, -500),
      );
      await tester.pumpAndSettle();
      expect(find.text('Agents · 1'), findsOneWidget);
      expect(find.text('Agent'), findsOneWidget);
      expect(find.text('Bot'), findsNothing);
    });

    testWidgets('Add members keeps its close control below the safe top', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(390, 844);
      tester.view.devicePixelRatio = 1;
      tester.view.viewPadding = const FakeViewPadding(top: 47, bottom: 34);
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      addTearDown(tester.view.resetViewPadding);
      addTearDown(tester.view.resetViewInsets);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
            ),
          ],
          directoryPeople: [
            UserProfile(pubkey: _directoryAlice, displayName: 'Alice'),
          ],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-add-members-row')),
      );
      await tester.tap(
        find.byKey(const ValueKey('channel-details-add-members-row')),
      );
      await tester.pumpAndSettle();

      final sheet = find.byType(BottomSheet).last;
      final closeButton = find.byTooltip('Close sheet');
      expect(closeButton, findsOneWidget);
      expect(tester.getTopLeft(sheet).dy, greaterThanOrEqualTo(47 + Grid.xs));
      expect(tester.getRect(closeButton).bottom, lessThan(844 - 300));
    });

    testWidgets('Add members submits selected directory users', (tester) async {
      List<String>? addedPubkeys;
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
            ),
          ],
          directoryPeople: [
            UserProfile(pubkey: _directoryAlice, displayName: 'Alice'),
          ],
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onAddMembers: (_, pubkeys) async => addedPubkeys = pubkeys,
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(
        tester,
        find.byKey(const ValueKey('channel-details-add-members-row')),
      );
      await tester.tap(
        find.byKey(const ValueKey('channel-details-add-members-row')),
      );
      await tester.pumpAndSettle();

      await tester.enterText(
        find.byKey(const ValueKey('add-channel-members-search')),
        'Al',
      );
      await tester.pump();
      await tester.pumpAndSettle();
      final rowSemantics = tester.getSemantics(
        find.byKey(const ValueKey('add-channel-member-$_directoryAlice')),
      );
      expect(rowSemantics.flagsCollection.isButton, isTrue);
      expect(rowSemantics.label, 'Alice');

      await tester.tap(
        find.byKey(const ValueKey('add-channel-member-$_directoryAlice')),
      );
      await tester.pump();
      // A pick moves to the chips above the search.
      expect(
        find.byKey(const ValueKey('add-channel-member-$_directoryAlice')),
        findsNothing,
      );
      expect(
        find.byKey(
          const ValueKey('add-channel-member-selected-$_directoryAlice'),
        ),
        findsOneWidget,
      );
      await tester.tap(
        find.byKey(const ValueKey('add-channel-members-submit')),
      );
      await tester.pumpAndSettle();

      expect(addedPubkeys, [_directoryAlice]);
      expect(
        find.byKey(const ValueKey('add-channel-members-search')),
        findsNothing,
      );
    });

    testWidgets(
      'keeps only rejected members selected after a partial failure',
      (tester) async {
        var attempts = 0;
        final submittedPubkeys = <List<String>>[];
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            members: [
              ChannelMember(
                pubkey: 'self',
                role: 'owner',
                joinedAt: DateTime(2025),
              ),
            ],
            directoryPeople: [
              UserProfile(pubkey: _directoryAlice, displayName: 'Alice'),
              UserProfile(pubkey: _directoryBob, displayName: 'Bob'),
            ],
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onAddMembers: (_, pubkeys) async {
                submittedPubkeys.add(pubkeys);
                attempts += 1;
                if (attempts == 1) {
                  throw const AddMembersException({_directoryBob: 'rejected'});
                }
              },
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(
          find.byKey(const ValueKey('channel-header-settings-trigger')),
        );
        await tester.pumpAndSettle();
        await _scrollDetailsTo(
          tester,
          find.byKey(const ValueKey('channel-details-add-members-row')),
        );
        await tester.tap(
          find.byKey(const ValueKey('channel-details-add-members-row')),
        );
        await tester.pumpAndSettle();

        Future<void> pick(String name, String pubkey) async {
          await tester.enterText(
            find.byKey(const ValueKey('add-channel-members-search')),
            name,
          );
          await tester.pump();
          await tester.pumpAndSettle();
          await tester.tap(find.byKey(ValueKey('add-channel-member-$pubkey')));
          await tester.pump();
        }

        await pick('Alice', _directoryAlice);
        await pick('Bob', _directoryBob);
        expect(
          find.byKey(
            const ValueKey('add-channel-member-selected-$_directoryAlice'),
          ),
          findsOneWidget,
        );
        expect(
          find.byKey(
            const ValueKey('add-channel-member-selected-$_directoryBob'),
          ),
          findsOneWidget,
        );
        await tester.tap(
          find.byKey(const ValueKey('add-channel-members-submit')),
        );
        await tester.pumpAndSettle();

        expect(attempts, 1);
        expect(
          find.byKey(
            const ValueKey('add-channel-member-selected-$_directoryAlice'),
          ),
          findsNothing,
        );
        // The successful add must not remain selected for a retry, nor be
        // offered again.
        expect(
          tester
              .widgetList<InputChip>(find.byType(InputChip))
              .map((chip) => chip.key)
              .toList(),
          [const ValueKey('add-channel-member-selected-$_directoryBob')],
        );
        await tester.enterText(
          find.byKey(const ValueKey('add-channel-members-search')),
          'Alice',
        );
        await tester.pump();
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('add-channel-member-$_directoryAlice')),
          findsNothing,
        );
        await tester.tap(
          find.byKey(const ValueKey('add-channel-members-submit')),
        );
        await tester.pumpAndSettle();
        expect(attempts, 2);
        expect(submittedPubkeys, [
          [_directoryAlice, _directoryBob],
          [_directoryBob],
        ]);
      },
    );

    testWidgets('hides composer for archived channels', (tester) async {
      final archivedChannel = _testChannel.copyWith(
        archivedAt: DateTime.utc(2025, 1, 2),
      );

      await tester.pumpWidget(
        _buildTestable(messages: const [], channel: archivedChannel),
      );
      await tester.pumpAndSettle();

      expect(find.text('Message'), findsNothing);
      expect(
        find.text('This conversation is archived and read-only on mobile.'),
        findsOneWidget,
      );
    });

    testWidgets('activity in another channel does not rebuild the open chat', (
      tester,
    ) async {
      final otherChannel = Channel(
        id: _otherChannelId,
        name: 'random',
        channelType: 'stream',
        visibility: 'open',
        description: '',
        createdBy: 'abc123',
        createdAt: DateTime(2025),
        memberCount: 5,
        isMember: true,
      );
      final channelsNotifier = _FakeChannelsNotifier([
        _testChannel,
        otherChannel,
      ]);
      final profiles = _FakeUserCacheNotifier({});
      await tester.pumpWidget(
        _buildTestable(
          userCacheNotifier: profiles,
          messages: [
            for (var i = 0; i < 5; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i, see #random',
                createdAt: 1000 + i,
              ),
          ],
          channelsNotifier: channelsNotifier,
        ),
      );
      await tester.pumpAndSettle();
      expect(find.byType(MessageContent), findsWidgets);

      final rebuilt = <Widget>[];
      debugOnRebuildDirtyWidget = (element, _) => rebuilt.add(element.widget);
      addTearDown(() => debugOnRebuildDirtyWidget = null);

      // A live event elsewhere republishes the whole list.
      channelsNotifier.setChannels([
        _testChannel,
        otherChannel.copyWith(lastMessageAt: DateTime.utc(2026)),
      ]);
      await tester.pumpAndSettle();

      expect(rebuilt.whereType<MessageContent>(), isEmpty);

      // A profile learned in another surface must not rebuild this ordinary
      // channel: the Solo naming hook is disabled here.
      rebuilt.clear();
      profiles.replace(
        UserProfile(pubkey: 'f' * 64, displayName: 'Unrelated profile'),
      );
      await tester.pumpAndSettle();
      expect(
        rebuilt.where(
          (widget) =>
              widget.runtimeType.toString() == '_ResolvedChannelDetailPage',
        ),
        isEmpty,
        reason: 'an unrelated profile must not rebuild the open channel page',
      );
    });

    testWidgets('clears the composer inset when membership is revoked', (
      tester,
    ) async {
      final channelsNotifier = _FakeChannelsNotifier([_testChannel]);
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'Hello',
              createdAt: 1000,
            ),
          ],
          channelsNotifier: channelsNotifier,
        ),
      );
      await tester.pumpAndSettle();

      final messageListFinder = find.byKey(
        const ValueKey('channel-message-list'),
      );
      expect(
        tester
            .widget<ScrollablePositionedList>(messageListFinder)
            .padding!
            .bottom,
        greaterThan(0),
      );
      expect(
        find.byKey(const ValueKey('channel-composer-dock')),
        findsOneWidget,
      );

      channelsNotifier.setChannels([_testChannel.copyWith(isMember: false)]);
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('channel-composer-dock')), findsNothing);
      expect(
        tester
            .widget<ScrollablePositionedList>(messageListFinder)
            .padding!
            .bottom,
        0,
      );
    });

    testWidgets('updates detail page state after joining a channel', (
      tester,
    ) async {
      final openChannel = _testChannel.copyWith(isMember: false);
      final channelsNotifier = _FakeChannelsNotifier([openChannel]);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: openChannel,
          channelsNotifier: channelsNotifier,
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onJoinChannel: (_) async {
              channelsNotifier.setChannels([
                openChannel.copyWith(isMember: true, memberCount: 6),
              ]);
            },
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Join conversation to send messages'), findsOneWidget);
      expect(find.text('Message'), findsNothing);

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(tester, find.text('Join conversation'));
      await tester.tap(find.text('Join conversation'));
      await tester.pumpAndSettle();

      expect(find.text('Join conversation'), findsNothing);
      expect(find.text('Join conversation to send messages'), findsNothing);

      expect(find.text('Message'), findsOneWidget);
    });

    testWidgets('joins an open channel from the footer Join button', (
      tester,
    ) async {
      final openChannel = _testChannel.copyWith(isMember: false);
      final channelsNotifier = _FakeChannelsNotifier([openChannel]);
      final joined = <String>[];

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: openChannel,
          channelsNotifier: channelsNotifier,
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onJoinChannel: (channelId) async {
              joined.add(channelId);
              channelsNotifier.setChannels([
                openChannel.copyWith(isMember: true),
              ]);
            },
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Message'), findsNothing);
      await tester.tap(find.byKey(const ValueKey('channel-join-button')));
      await tester.pumpAndSettle();

      expect(joined, [openChannel.id]);
      expect(find.byKey(const ValueKey('channel-join-button')), findsNothing);
      expect(find.text('Message'), findsOneWidget);
    });

    testWidgets(
      'a refused join keeps Join; an unconfirmed one offers a check',
      (tester) async {
        final openChannel = _testChannel.copyWith(isMember: false);
        final channelsNotifier = _FakeChannelsNotifier([openChannel]);
        final outcomes = <Object>[
          StateError('rejected'),
          const ChannelJoinUnconfirmed(),
        ];
        final rechecks = <String>[];

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            channel: openChannel,
            channelsNotifier: channelsNotifier,
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onJoinChannel: (_) async => throw outcomes.removeAt(0),
              onRecheckJoin: (channelId) async {
                rechecks.add(channelId);
                channelsNotifier.setChannels([
                  openChannel.copyWith(isMember: true),
                ]);
              },
            ),
          ),
        );
        await tester.pumpAndSettle();
        final joinButton = find.byKey(const ValueKey('channel-join-button'));

        await tester.tap(joinButton);
        await tester.pumpAndSettle();
        expect(
          find.text('Couldn’t join conversation. Try again.'),
          findsOneWidget,
        );
        expect(find.widgetWithText(FilledButton, 'Join'), findsOneWidget);
        expect(tester.widget<FilledButton>(joinButton).onPressed, isNotNull);
        // The toast sits over the footer until it goes away.
        ScaffoldMessenger.of(tester.element(joinButton)).hideCurrentSnackBar();
        await tester.pumpAndSettle();

        await tester.tap(joinButton);
        await tester.pumpAndSettle();
        expect(find.text('Join sent, but not confirmed yet'), findsOneWidget);
        expect(
          find.widgetWithText(FilledButton, 'Check again'),
          findsOneWidget,
        );
        expect(find.text('Message'), findsNothing);

        await tester.tap(joinButton);
        await tester.pumpAndSettle();
        expect(rechecks, [openChannel.id]);
        expect(outcomes, isEmpty);
        expect(joinButton, findsNothing);
        expect(find.text('Message'), findsOneWidget);
      },
    );

    testWidgets('a guest-join channel reads as read-only with no Join', (
      tester,
    ) async {
      final guestChannel = _testChannel.copyWith(
        isMember: false,
        joinsAsGuest: true,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: guestChannel,
          channelsNotifier: _FakeChannelsNotifier([guestChannel]),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('This conversation is read-only'), findsOneWidget);
      expect(find.byKey(const ValueKey('channel-join-button')), findsNothing);
      expect(find.text('Message'), findsNothing);
    });

    testWidgets('offers no Join button for a private channel preview', (
      tester,
    ) async {
      final privateChannel = Channel(
        id: _channelId,
        name: 'general',
        channelType: 'stream',
        visibility: 'private',
        description: '',
        createdBy: 'abc123',
        createdAt: DateTime(2025),
        memberCount: 5,
        isMember: false,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: privateChannel,
          channelsNotifier: _FakeChannelsNotifier([privateChannel]),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('You’re previewing this conversation'), findsOneWidget);
      expect(find.byKey(const ValueKey('channel-join-button')), findsNothing);
    });

    testWidgets('a regular channel co-owner can leave', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            for (final key in ['self', 'other'])
              ChannelMember(
                pubkey: key,
                role: 'owner',
                joinedAt: DateTime(2025),
              ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(tester, find.text('Leave conversation'));
      expect(find.text('Leave conversation'), findsOneWidget);
    });

    testWidgets('Leave lives on the detail page instead of Manage', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'admin',
              joinedAt: DateTime(2025),
            ),
          ],
          createChannelActions: (ref) => _FakeChannelActions(ref),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await _scrollDetailsTo(tester, find.text('Leave conversation'));
      final card = tester.widget<AppListCard>(
        find.byKey(const ValueKey('channel-details-lifecycle-card')),
      );
      expect((card.children.last as AppListRow).title, 'Leave conversation');
      expect(find.text('Delete conversation'), findsNothing);
      await tester.tap(find.text('Leave conversation').last);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Leave'));
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
        findsNothing,
      );
    });

    testWidgets(
      'Leave from details in the conversation pane keeps the list',
      (tester) async {
        tester.view.devicePixelRatio = 1;
        tester.view.physicalSize = const Size(402, 874);
        addTearDown(tester.view.reset);
        final pane = ConversationPaneController();
        addTearDown(pane.dispose);
        final navigator = _RecordingNavigatorObserver();
        String? leftChannel;
        final list = Builder(
          builder: (_) => Scaffold(
            body: Center(
              child: TextButton(
                onPressed: () => pane.open(
                  _testChannel.id,
                  (_) => ChannelDetailPage(channel: _testChannel),
                ),
                child: const Text('Open conversation'),
              ),
            ),
          ),
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            members: [
              ChannelMember(
                pubkey: 'self',
                role: 'admin',
                joinedAt: DateTime(2025),
              ),
            ],
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (id) async => leftChannel = id,
            ),
            navigatorObservers: [navigator],
            home: AdaptiveConversationPane(controller: pane, list: list),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.text('Open conversation'));
        await tester.pumpAndSettle();
        if (defaultTargetPlatform == TargetPlatform.iOS) {
          tester
              .widget<IosNavigationBar>(find.byType(IosNavigationBar))
              .onTitlePressed!();
        } else {
          await tester.tap(
            find.byKey(const ValueKey('channel-header-settings-trigger')),
          );
        }
        await tester.pumpAndSettle();
        await _scrollDetailsTo(tester, find.text('Leave conversation'));
        await tester.tap(find.text('Leave conversation').last);
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Leave'));
        await tester.pumpAndSettle();
        expect(leftChannel, _testChannel.id);
        expect(tester.takeException(), isNull);
        expect(
          navigator.poppedRoutes.contains(navigator.pushedRoutes.first),
          isFalse,
          reason:
              'A channel lifecycle action must never pop the workspace root',
        );
        expect(find.byType(ChannelDetailsPage), findsNothing);
        expect(find.text('Open conversation'), findsOneWidget);
        expect(find.byType(ChannelDetailPage), findsNothing);
      },
      variant: TargetPlatformVariant({
        TargetPlatform.android,
        TargetPlatform.iOS,
      }),
    );

    testWidgets('keeps manage sheet dismissible with a long canvas', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
            ),
          ],
          canvasContent: List.generate(
            80,
            (index) => 'Canvas line $index',
          ).join('\n'),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('channel-details-edit-action')),
      );
      await tester.pumpAndSettle();

      final sheet = find.byType(BottomSheet).last;
      expect(find.byType(BottomSheet), findsOneWidget);
      expect(tester.getSize(sheet).height, greaterThan(640));

      final sheetTop = tester.getTopLeft(sheet).dy;
      await tester.dragFrom(
        Offset(tester.view.physicalSize.width / 2, sheetTop + 12),
        const Offset(0, 800),
      );
      await tester.pumpAndSettle();

      expect(find.text('Edit conversation'), findsNothing);
    });

    testWidgets('Edit updates name and description without legacy fields', (
      tester,
    ) async {
      String? updatedName;
      String? updatedDescription;
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          members: [
            ChannelMember(
              pubkey: 'self',
              role: 'owner',
              joinedAt: DateTime(2025),
            ),
          ],
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onUpdateChannel: (_, name, description) async {
              updatedName = name;
              updatedDescription = description;
            },
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-header-settings-trigger')),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('channel-details-edit-action')),
      );
      await tester.pumpAndSettle();

      expect(find.text('Mute'), findsOneWidget);
      expect(find.text('Leave conversation'), findsNothing);
      expect(find.text('Topic'), findsNothing);
      expect(find.text('Purpose'), findsNothing);
      expect(find.text('Add Canvas'), findsOneWidget);

      expect(find.text('Edit conversation'), findsOneWidget);
      await tester.enterText(
        find.byKey(const ValueKey('manage-channel-name')),
        '  #renamed  ',
      );
      await tester.enterText(
        find.byKey(const ValueKey('manage-channel-description')),
        'A new description',
      );
      await tester.pump();
      await tester.tap(
        find.byKey(const ValueKey('manage-channel-save-details')),
      );
      await tester.pumpAndSettle();
      expect(updatedName, 'renamed');
      expect(updatedDescription, 'A new description');
      expect(find.text('renamed'), findsOneWidget);
      expect(find.text('A new description'), findsOneWidget);
      await _scrollDetailsTo(tester, find.text('Delete conversation'));
      final lifecycle = tester.widget<AppListCard>(
        find.byKey(const ValueKey('channel-details-lifecycle-card')),
      );
      expect(
        (lifecycle.children.last as AppListRow).title,
        'Delete conversation',
      );
      expect(find.text('Leave conversation'), findsNothing);
    });

    testWidgets('shows empty state when no messages', (tester) async {
      await tester.pumpWidget(_buildTestable(messages: []));
      await tester.pumpAndSettle();

      expect(find.text('No messages yet'), findsOneWidget);
      expect(find.text('Be the first to say something!'), findsOneWidget);
    });

    testWidgets('renders text messages with author and content', (
      tester,
    ) async {
      final messages = [
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'Hello world!',
          createdAt: 1000,
        ),
        _textMsg(
          id: 'msg2',
          pubkey: 'bob',
          content: 'Hey Alice!',
          createdAt: 1100,
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(
              pubkey: 'alice',
              displayName: 'Alice',
              nip05Handle: 'alice@example.com',
            ),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText('Hello world!'), findsOneWidget);
      expect(findRichText('Hey Alice!'), findsOneWidget);
      expect(find.text('Alice'), findsOneWidget);
      expect(find.text('alice@example.com'), findsOneWidget);
      expect(find.text('Bob'), findsOneWidget);
      final messageAvatars = find.descendant(
        of: find.byKey(const ValueKey('channel-message-list')),
        matching: find.byType(CircleAvatar),
      );
      expect(messageAvatars, findsNWidgets(2));
      for (final avatar in messageAvatars.evaluate()) {
        expect(
          tester.getSize(find.byWidget(avatar.widget)),
          const Size.square(messageAvatarSize),
        );
      }
      final aliceName = find.text('Alice');
      final aliceText = tester.widget<Text>(aliceName);
      expect(aliceText.style?.fontSize, 12);
      expect(aliceText.style?.fontWeight, FontWeight.w500);
      expect(aliceText.style?.height, 1.25);
      final aliceUsername = tester.widget<Text>(
        find.byKey(const ValueKey('message-username-msg1')),
      );
      final aliceTimestamp = tester.widget<Text>(
        find.byKey(const ValueKey('message-timestamp-msg1')),
      );
      expect(aliceUsername.style?.fontSize, 12);
      expect(aliceUsername.style?.fontWeight, FontWeight.w400);
      expect(aliceUsername.style?.height, 1.25);
      expect(aliceTimestamp.style?.fontSize, 12);
      expect(aliceTimestamp.style?.fontWeight, FontWeight.w400);
      final timeFinder = find.byKey(const ValueKey('message-timestamp-msg1'));
      expect(
        tester.getCenter(timeFinder).dy,
        closeTo(tester.getCenter(aliceName).dy, 0.01),
      );
      expect(aliceTimestamp.style?.color, aliceText.style?.color);
      expect(aliceTimestamp.style?.fontSize, aliceText.style!.fontSize!);
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('message-row-msg1')),
          matching: find.text('·'),
        ),
        findsNothing,
      );
      final helloContent = findRichText('Hello world!');
      final helloText = tester.widget<RichText>(helloContent);
      expect(
        effectiveFontSizeForText(helloText.text, 'Hello world!'),
        chatBodyTextStyle.fontSize,
      );
      final messageList = tester.widget<ScrollablePositionedList>(
        find.byKey(const ValueKey('channel-message-list')),
      );
      final composerDock = find.byKey(const ValueKey('channel-composer-dock'));
      final composerDockHeight = tester.getSize(composerDock).height;
      expect(messageList.padding!.bottom, composerDockHeight);
      expect(
        tester
            .getBottomLeft(find.byKey(const ValueKey('channel-message-list')))
            .dy,
        greaterThan(tester.getTopLeft(composerDock).dy),
      );
      final newestMessageGroup = tester.widget<Padding>(
        find.byKey(const ValueKey('channel-message-group-msg2')),
      );
      expect(
        newestMessageGroup.padding,
        const EdgeInsets.only(bottom: Grid.xs),
      );
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsNothing,
      );
      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsNothing,
      );
    });

    testWidgets('composer growth reuses rows, recounts refresh them', (
      tester,
    ) async {
      final messages = [
        _textMsg(id: 'msg1', pubkey: 'alice', content: 'Hello world!'),
        _textMsg(id: 'msg2', pubkey: 'bob', content: 'Hey Alice!'),
      ];
      final summaries = {
        'msg1': const ChannelWindowThreadSummary(
          replyCount: 2,
          descendantCount: 2,
          lastReplyAt: 1000,
          participantPubkeys: ['bob'],
        ),
      };
      final notifier = _FakeMessagesNotifier(messages, summaries: summaries);
      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          messagesNotifier: notifier,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          threadReplies: const {'msg1': []},
        ),
      );
      await tester.pumpAndSettle();
      expect(findRichText('2 replies'), findsOneWidget);

      Widget row(String id) =>
          tester.widget(find.byKey(ValueKey('channel-message-send-$id')));
      double listInset() => tester
          .widget<ScrollablePositionedList>(
            find.byKey(const ValueKey('channel-message-list')),
          )
          .padding!
          .bottom;
      final rowsBefore = [row('msg1'), row('msg2')];
      final insetBefore = listInset();

      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField), 'one\ntwo\nthree\nfour');
      await tester.pumpAndSettle();

      // The list moved up for the taller composer without rebuilding rows.
      expect(listInset(), greaterThan(insetBefore));
      expect(row('msg1'), same(rowsBefore[0]));
      expect(row('msg2'), same(rowsBefore[1]));

      // A relay recount changes only the summary, so the next list rebuild
      // must refresh that row while leaving the others alone.
      summaries['msg1'] = const ChannelWindowThreadSummary(
        replyCount: 3,
        descendantCount: 3,
        lastReplyAt: 1000,
        participantPubkeys: ['bob'],
      );
      await tester.enterText(
        find.byType(TextField),
        'one\ntwo\nthree\nfour\nfive',
      );
      await tester.pumpAndSettle();
      expect(findRichText('3 replies'), findsOneWidget);
      expect(row('msg2'), same(rowsBefore[1]));
    });

    testWidgets('keeps animated message avatars static and transparent', (
      tester,
    ) async {
      const posterUrl = 'https://relay.example/media/alice-poster.png';
      const animationUrl = 'https://relay.example/media/alice-avatar.png';
      final profileUrl =
          '$posterUrl#buzz-anim=${Uri.encodeComponent(animationUrl)}';
      final mediaClient = http_testing.MockClient(
        (_) async => http.Response.bytes(_transparentPng, 200),
      );
      addTearDown(mediaClient.close);

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(id: 'animated-avatar', pubkey: 'alice', content: 'Hello'),
          ],
          users: {
            'alice': UserProfile(
              pubkey: 'alice',
              displayName: 'Alice',
              avatarUrl: profileUrl,
            ),
          },
          mediaClient: mediaClient,
        ),
      );
      await tester.pumpAndSettle();

      expect(
        tester
            .widget<CircleAvatar>(
              find.descendant(
                of: find.byKey(const ValueKey('channel-message-list')),
                matching: find.byType(CircleAvatar),
              ),
            )
            .backgroundColor,
        Colors.transparent,
      );
      expect(tester.widget<MediaImage>(find.byType(MediaImage)).url, posterUrl);
      expect(
        find.byKey(const ValueKey('progressive-animated-avatar-animation')),
        findsNothing,
      );
    });

    testWidgets('long press opens the reaction sheet', (tester) async {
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
        _buildTestable(
          messages: [
            _systemMsg(
              id: 'reaction-target',
              payload: {
                'type': 'member_joined',
                'actor': 'alice',
                'target': 'bob',
              },
            ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      await tester.longPress(
        find.byKey(const ValueKey('system-message-row-reaction-target')),
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('quick-reaction-more')), findsOneWidget);
      expect(
        find.byWidgetPredicate(
          (widget) =>
              widget.key is ValueKey<String> &&
              (widget.key! as ValueKey<String>).value.startsWith(
                'quick-reaction-',
              ),
        ),
        findsNWidgets(6),
      );
      expect(find.byType(BottomSheet), findsOneWidget);
      expect(find.text('Copy text'), findsNothing);
      expect(findRichText(' added '), findsOneWidget);
      expect(hapticCalls, hasLength(1));
      expect(hapticCalls.single.arguments, 'HapticFeedbackType.mediumImpact');

      Navigator.of(tester.element(find.byType(BottomSheet))).pop();
      await tester.pumpAndSettle();
      expect(messageActionBackdropActive.value, isFalse);
    });

    testWidgets('long press survives a message rebuild during the hold', (
      tester,
    ) async {
      final userCache = _FakeUserCacheNotifier({
        'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
      });
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _systemMsg(
              id: 'rebuild-target',
              payload: {'type': 'channel_archived', 'actor': 'alice'},
            ),
          ],
          userCacheNotifier: userCache,
        ),
      );
      await tester.pumpAndSettle();

      final target = find.byKey(
        const ValueKey('system-message-row-rebuild-target'),
      );
      final gesture = await tester.startGesture(tester.getCenter(target));
      await tester.pump(const Duration(milliseconds: 250));
      userCache.replace(
        const UserProfile(pubkey: 'alice', displayName: 'Alice Updated'),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));
      await gesture.up();
      await tester.pumpAndSettle();

      expect(find.byType(BottomSheet), findsOneWidget);

      Navigator.of(tester.element(find.byType(BottomSheet))).pop();
      await tester.pumpAndSettle();
      expect(messageActionBackdropActive.value, isFalse);
    });

    testWidgets('long press works over nested rich message content', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      const firstImage = 'https://example.com/media/first.png';
      const secondImage = 'https://example.com/media/second.png';
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'rich-reaction-target',
              pubkey: 'alice',
              content:
                  'Gallery\n'
                  '![First]($firstImage)\n'
                  '![Second]($secondImage)',
              extraTags: const [
                ['imeta', 'url $firstImage', 'm image/png'],
                ['imeta', 'url $secondImage', 'm image/png'],
              ],
            ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      await tester.longPress(find.byKey(const ValueKey('message-media-stack')));
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('quick-reaction-more')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('message-action-preview')),
        findsNothing,
      );
      expect(find.byType(BottomSheet), findsOneWidget);
      expect(find.text('Copy text'), findsOneWidget);

      Navigator.of(tester.element(find.byType(BottomSheet))).pop();
      await tester.pumpAndSettle();
      expect(messageActionBackdropActive.value, isFalse);
    });

    testWidgets(
      'keeps photo stacks body-aligned and avatars visible while cycling',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        const firstImage = 'https://example.com/media/first.png';
        const secondImage = 'https://example.com/media/second.png';
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _textMsg(
                id: 'gallery',
                pubkey: 'alice',
                content:
                    'Gallery\n'
                    '![First]($firstImage)\n'
                    '![Second]($secondImage)',
                extraTags: const [
                  ['imeta', 'url $firstImage', 'm image/png'],
                  ['imeta', 'url $secondImage', 'm image/png'],
                ],
              ),
            ],
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final carousel = find.byKey(const ValueKey('message-media-stack'));
        final imageCount = find.byKey(
          const ValueKey('message-media-carousel-count'),
        );
        final carouselRect = tester.getRect(carousel);
        expect(imageCount, findsNothing);
        expect(
          tester
              .widget<Semantics>(
                find.byKey(const ValueKey('message-media-stack-semantics')),
              )
              .properties
              .value,
          'Photo 1 of 2',
        );
        expect(
          carouselRect.left + messageBubbleHorizontalInset,
          tester
              .getRect(find.byKey(const ValueKey('message-author-gallery')))
              .left,
        );
        expect(
          carouselRect.right,
          lessThanOrEqualTo(tester.view.physicalSize.width),
        );
        final galleryAvatar = find.descendant(
          of: find.byKey(const ValueKey('message-row-gallery')),
          matching: find.byType(MessageMediaAvatar),
        );
        double avatarOpacity() => tester
            .widget<Opacity>(
              find
                  .descendant(of: galleryAvatar, matching: find.byType(Opacity))
                  .first,
            )
            .opacity;
        expect(avatarOpacity(), 1);
        await tester.drag(carousel, const Offset(-140, 0));
        await tester.pumpAndSettle();
        expect(
          tester
              .widget<Semantics>(
                find.byKey(const ValueKey('message-media-stack-semantics')),
              )
              .properties
              .value,
          'Photo 2 of 2',
        );
        expect(avatarOpacity(), 1);
        await tester.drag(carousel, const Offset(140, 0));
        await tester.pumpAndSettle();
        expect(
          tester
              .widget<Semantics>(
                find.byKey(const ValueKey('message-media-stack-semantics')),
              )
              .properties
              .value,
          'Photo 1 of 2',
        );
        expect(avatarOpacity(), 1);

        final messageMaterial = find
            .ancestor(
              of: find.byKey(const ValueKey('message-row-gallery')),
              matching: find.byType(Material),
            )
            .first;
        expect(
          tester.widget<Material>(messageMaterial).clipBehavior,
          Clip.none,
        );
      },
    );

    testWidgets('places connected reply links below the reaction tray', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _reaction(id: 'reaction-root', targetId: threadIdRoot),
            _textMsg(
              id: threadIdRoot,
              pubkey: 'alice',
              content: 'Thread head',
              createdAt: 1000,
            ),
            _textMsg(
              id: 'reply-1',
              pubkey: 'bob',
              content: 'First reply',
              createdAt: 1100,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
            _textMsg(
              id: 'reply-2',
              pubkey: 'carol',
              content: 'Second reply',
              createdAt: 1200,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('2 replies'), findsOneWidget);
      expect(find.byIcon(BuzzIcons.messageSquareReply), findsNothing);
      expect(find.byType(SmallAvatar), findsNWidgets(2));
      for (final avatar in find.byType(SmallAvatar).evaluate()) {
        expect(
          tester.getSize(find.byWidget(avatar.widget)),
          const Size.square(20),
        );
      }
      final pill = find.byKey(const ValueKey('thread-summary-$threadIdRoot'));
      final tray = find.byKey(const ValueKey('combined-reaction-tray'));
      expect(
        tester.getTopLeft(pill).dy,
        greaterThanOrEqualTo(tester.getBottomLeft(tray).dy),
      );
      expect(tester.getSize(pill).height, greaterThanOrEqualTo(44));
      final body = find.text('Thread head', findRichText: true);
      expect(
        tester.getTopLeft(pill).dy,
        lessThan(tester.getBottomLeft(body).dy + 64),
      );
      await tester.tap(pill);
      await tester.pumpAndSettle();
      expect(find.byType(ThreadDetailPage), findsOneWidget);
    });

    testWidgets('constrains reply summaries at accessibility text sizes', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      final lastReplyAt =
          DateTime.now().millisecondsSinceEpoch ~/ 1000 - 59 * 60;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: threadIdRoot,
              pubkey: 'alice',
              content: 'Thread head',
              createdAt: lastReplyAt - 300,
            ),
            for (var i = 0; i < 4; i++)
              _textMsg(
                id: 'reply-$i',
                pubkey: 'participant-$i',
                content: 'Reply $i',
                createdAt: lastReplyAt - 2 + i,
                extraTags: const [
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
          ],
          channel: _testChannel.copyWith(archivedAt: DateTime.now()),
          textScaler: const TextScaler.linear(2),
        ),
      );
      await tester.pumpAndSettle();

      final summaryText = tester.widget<RichText>(findRichText('4 replies'));
      expect(summaryText.maxLines, 2);
      expect(summaryText.overflow, TextOverflow.ellipsis);
      expect(find.byType(SmallAvatar), findsNWidgets(3));
      expect(tester.takeException(), isNull);
    });

    testWidgets('channel catch-up hides the oldest unread jump', (
      tester,
    ) async {
      final messages = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final channelsNotifier = _FakeChannelsNotifier(
        [_testChannel],
        observedUnread: {
          _channelId: [
            makeObservedUnreadEvent(
              id: 'msg21',
              createdAt: 1021,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
          ],
        },
      );
      // The channel mark is older than msg21, but the web app's catch-up
      // mark covers it.
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1020, 'activity:$_channelId': 1039},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          channelsNotifier: channelsNotifier,
          readStateNotifier: readState,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
        findsNothing,
      );
    });

    testWidgets('jumps to the oldest unread with compact inverse controls', (
      tester,
    ) async {
      final messages = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final channelsNotifier = _FakeChannelsNotifier(
        [_testChannel],
        observedUnread: {
          _channelId: [
            makeObservedUnreadEvent(
              id: 'msg21',
              createdAt: 1021,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
          ],
        },
      );
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1020},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          channelsNotifier: channelsNotifier,
          readStateNotifier: readState,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final unreadButton = find.byKey(
        const ValueKey('channel-jump-to-oldest-unread'),
      );
      expect(unreadButton, findsOneWidget);
      expect(find.byTooltip('Jump to oldest unread message'), findsOneWidget);
      expect(
        find.descendant(
          of: unreadButton,
          matching: find.byIcon(BuzzIcons.chevronUp),
        ),
        findsOneWidget,
      );
      expect(tester.getSize(unreadButton), const Size.square(48));
      final unreadRect = tester.getRect(unreadButton);
      expect(
        unreadRect.top,
        frostedAppBarHeight(
              tester.element(unreadButton),
              bottomHeight: Grid.xxs,
              titleContentHeight: tester
                  .widget<FrostedAppBar>(find.byType(FrostedAppBar).first)
                  .titleContentHeight,
            ) +
            Grid.xs,
      );
      expect(find.text('Latest'), findsNothing);

      await tester.tap(unreadButton);
      await tester.pumpAndSettle();

      expect(findRichText('Message 21'), findsOneWidget);
      expect(unreadButton, findsNothing);
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsOneWidget,
      );
      expect(find.text('Latest'), findsNothing);
      expect(find.byIcon(BuzzIcons.arrowDown), findsOneWidget);
      expect(find.byTooltip('Jump to latest message'), findsOneWidget);
    });

    for (final gesture in ['status bar', 'scroll']) {
      testWidgets('Me history uses selected provider for $gesture', (
        tester,
      ) async {
        final notifier = _FakeMessagesNotifier(
          [
            for (var i = 50; i < 250; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i',
                createdAt: 1000 + i,
              ),
          ],
          olderPages: [
            [
              for (var i = 0; i < 50; i++)
                _textMsg(
                  id: 'msg$i',
                  pubkey: 'alice',
                  content: 'Message $i',
                  createdAt: 1000 + i,
                ),
            ],
          ],
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: notifier,
            personalChat: true,
            disableAnimations: true,
          ),
        );
        await tester.pumpAndSettle();
        if (gesture == 'status bar') {
          await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
            'flutter/status_bar',
            const JSONMethodCodec().encodeMethodCall(
              const MethodCall('handleScrollToTop'),
            ),
            (_) {},
          );
          await tester.pumpAndSettle();
        } else {
          final list = tester.widget<ScrollablePositionedList>(
            find.byType(ScrollablePositionedList),
          );
          list.itemScrollController!.jumpTo(index: 195);
          await tester.pumpAndSettle();
          await tester.drag(
            find.byType(ScrollablePositionedList),
            const Offset(0, 350),
          );
          await tester.pumpAndSettle();
        }
        expect(notifier.fetchOlderCalls, greaterThan(0));
        if (gesture == 'status bar') {
          expect(findRichText('Message 0'), findsOneWidget);
        } else {
          // Scroll pagination extends the visible provider, even if the user
          // has not scrolled through every newly loaded row yet.
          expect(
            ProviderScope.containerOf(
              tester.element(find.byType(ChannelDetailPage)),
            ).read(meMessagesProvider(_channelId)).requireValue.first.id,
            'msg0',
          );
        }
      }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));
    }

    testWidgets('status bar jumps within saved rows before history is ready', (
      tester,
    ) async {
      final saved = [
        for (var i = 1; i <= 35; i++)
          _textMsg(
            id: 'saved-$i',
            pubkey: 'alice',
            content: i == 1 ? 'Oldest saved message' : 'Saved message $i',
            createdAt: 1000 + i,
          ),
      ];
      final notifier = _FakeMessagesNotifier(
        [],
        hasLoadedMessages: false,
        failOlderFetch: true,
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: notifier,
          disableAnimations: true,
          savedPreview: Future.value((
            events: saved,
            summaries: <String, ChannelWindowThreadSummary>{},
          )),
        ),
      );
      await tester.pumpAndSettle();
      expect(findRichText('Oldest saved message'), findsNothing);
      await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
        'flutter/status_bar',
        const JSONMethodCodec().encodeMethodCall(
          const MethodCall('handleScrollToTop'),
        ),
        (_) {},
      );
      await tester.pumpAndSettle();
      expect(findRichText('Oldest saved message'), findsOneWidget);
      expect(notifier.fetchOlderCalls, 0);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    for (final personal in [false, true]) {
      testWidgets(
        'loads history through the oldest unread boundary personal=$personal',
        (tester) async {
          final newestPage = [
            for (var i = 50; i < 250; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i',
                createdAt: 1000 + i,
                extraTags: personal
                    ? [
                        ['e', threadIdThreadDashRoot, '', 'reply'],
                      ]
                    : const [],
              ),
          ];
          final olderPage = [
            for (var i = 0; i < 50; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i',
                createdAt: 1000 + i,
                extraTags: personal
                    ? [
                        ['e', threadIdThreadDashRoot, '', 'reply'],
                      ]
                    : const [],
              ),
          ];
          final messagesNotifier = _FakeMessagesNotifier(
            personal ? newestPage : const [],
            hasLoadedMessages: personal,
            olderPages: [olderPage],
          );
          final channelsNotifier = _FakeChannelsNotifier(
            [_testChannel],
            observedUnread: {
              _channelId: [
                makeObservedUnreadEvent(
                  id: 'msg21',
                  createdAt: 1021,
                  rootId: personal ? threadIdThreadDashRoot : null,
                  highPriority: false,
                  channelType: 'stream',
                  isThreadedReply: personal,
                ),
              ],
            },
          );
          final readState = _SynchronousReadStateNotifier(
            const ReadStateState(
              isReady: true,
              pubkey: 'self',
              contexts: {_channelId: 1020},
              version: 0,
            ),
          );

          await tester.pumpWidget(
            _buildTestable(
              personalChat: personal,
              messages: const [],
              messagesNotifier: messagesNotifier,
              channelsNotifier: channelsNotifier,
              readStateNotifier: readState,
              savedPreview: personal
                  ? null
                  : Future.value((
                      events: newestPage,
                      summaries: <String, ChannelWindowThreadSummary>{},
                    )),
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              },
            ),
          );
          await tester.pumpAndSettle();

          if (!personal) {
            expect(messagesNotifier.fetchOlderCalls, 0);
            messagesNotifier.setMessages(newestPage);
            await tester.pump();
            await tester.pump(const Duration(milliseconds: 1));
            await tester.pumpAndSettle();
            expect(messagesNotifier.fetchOlderCalls, 1);
          }

          await tester.tap(
            find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
          );
          await tester.pumpAndSettle();

          expect(findRichText('Message 21'), findsOneWidget);
          expect(findRichText('Message 50'), findsNothing);
          expect(messagesNotifier.fetchOlderCalls, 1);
        },
      );
    }
    testWidgets('does not load history for threaded-only unread events', (
      tester,
    ) async {
      final newestPage = [
        for (var i = 50; i < 100; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final olderPage = [
        for (var i = 0; i < 50; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        newestPage,
        olderPages: [olderPage],
      );
      final channelsNotifier = _FakeChannelsNotifier(
        [_testChannel],
        observedUnread: {
          _channelId: [
            makeObservedUnreadEvent(
              id: 'thread-reply',
              createdAt: 1021,
              rootId: threadIdThreadDashRoot,
              highPriority: true,
              channelType: 'stream',
              isThreadedReply: true,
            ),
          ],
        },
      );
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1020},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          channelsNotifier: channelsNotifier,
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 0);
      expect(
        find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
        findsNothing,
      );
    });

    testWidgets('caps unread target history loading', (tester) async {
      final newestPage = [
        for (var i = 250; i < 300; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final olderPages = [
        for (var page = 4; page >= 0; page--)
          [
            for (var i = page * 50; i < (page + 1) * 50; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i',
                createdAt: 1000 + i,
              ),
          ],
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        newestPage,
        olderPages: olderPages,
      );
      final channelsNotifier = _FakeChannelsNotifier(
        [_testChannel],
        observedUnread: {
          _channelId: [
            makeObservedUnreadEvent(
              id: 'missing-target',
              createdAt: 1001,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
            makeObservedUnreadEvent(
              id: 'msg275',
              createdAt: 1275,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
          ],
        },
      );
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          channelsNotifier: channelsNotifier,
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();

      // History requests are deliberately scheduled after the current frame.
      // Advance the test clock until the capped chain has settled.
      for (
        var frame = 0;
        frame < 8 && messagesNotifier.fetchOlderCalls < 4;
        frame++
      ) {
        await tester.pump(const Duration(milliseconds: 1));
      }

      expect(messagesNotifier.fetchOlderCalls, 4);
      final unreadButton = find.byKey(
        const ValueKey('channel-jump-to-oldest-unread'),
      );
      expect(unreadButton, findsOneWidget);
      await tester.tap(unreadButton);
      await tester.pumpAndSettle();
      expect(findRichText('Message 275'), findsOneWidget);
    });

    testWidgets('stops loading the unread boundary after a failed page', (
      tester,
    ) async {
      final messages = [
        for (var i = 50; i < 100; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        messages,
        failOlderFetch: true,
      );
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1020},
          version: 0,
          forcedUnreadContexts: {_channelId: _channelId},
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          readStateNotifier: readState,
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
        findsNothing,
      );
      expect(find.bySemanticsLabel('Loading older messages'), findsNothing);
    });

    testWidgets('falls back when the oldest unread row is deleted', (
      tester,
    ) async {
      final messagesNotifier = _FakeMessagesNotifier([
        _textMsg(
          id: 'deleted-oldest',
          pubkey: 'alice',
          content: 'Deleted oldest',
          createdAt: 1021,
        ),
        _textMsg(
          id: 'reachable-unread',
          pubkey: 'alice',
          content: 'Reachable unread',
          createdAt: 1022,
        ),
        _deletion(
          id: 'delete-oldest',
          targetIds: ['deleted-oldest'],
          createdAt: 1023,
        ),
      ]);
      final channelsNotifier = _FakeChannelsNotifier(
        [_testChannel],
        observedUnread: {
          _channelId: [
            makeObservedUnreadEvent(
              id: 'deleted-oldest',
              createdAt: 1021,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
            makeObservedUnreadEvent(
              id: 'reachable-unread',
              createdAt: 1022,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
          ],
        },
      );
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1020},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          channelsNotifier: channelsNotifier,
          readStateNotifier: readState,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final unreadButton = find.byKey(
        const ValueKey('channel-jump-to-oldest-unread'),
      );
      expect(unreadButton, findsOneWidget);
      await tester.tap(unreadButton);
      await tester.pumpAndSettle();
      expect(findRichText('Reachable unread'), findsOneWidget);
    });

    testWidgets(
      'settles the unread jump each time history silently reaches its oldest page',
      (tester) async {
        final readMessage = _textMsg(
          id: 'read',
          pubkey: 'alice',
          content: 'Already read',
          createdAt: 1010,
        );
        final messagesNotifier = _SilentOldestMessagesNotifier([readMessage]);
        final channelsNotifier = _FakeChannelsNotifier(
          [_testChannel],
          observedUnread: {
            _channelId: [
              for (final (id, createdAt) in [
                ('never-loaded', 1021),
                ('reachable-unread', 1022),
              ])
                makeObservedUnreadEvent(
                  id: id,
                  createdAt: createdAt,
                  rootId: null,
                  highPriority: false,
                  channelType: 'stream',
                  isThreadedReply: false,
                ),
            ],
          },
        );
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {_channelId: 1020},
            version: 0,
          ),
        );
        final unreadButton = find.byKey(
          const ValueKey('channel-jump-to-oldest-unread'),
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            channelsNotifier: channelsNotifier,
            readStateNotifier: readState,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await _settleThenFinishFetch(tester);
        // The first fetch reached the oldest page with no unread row loaded.
        expect(messagesNotifier.fetchOlderCalls, 1);
        expect(unreadButton, findsNothing);

        // A reconnect forgets the oldest page and reloads the window, now
        // with an unread row; the next fetch reaches the oldest page again.
        messagesNotifier.reconnect([
          readMessage,
          _textMsg(
            id: 'reachable-unread',
            pubkey: 'alice',
            content: 'Reachable unread',
            createdAt: 1022,
          ),
        ]);
        await _settleThenFinishFetch(tester);
        expect(messagesNotifier.fetchOlderCalls, 2);
        expect(unreadButton, findsOneWidget);
      },
    );

    testWidgets('pages past a loaded forced unread for an older target', (
      tester,
    ) async {
      final newestPage = [
        for (var i = 50; i < 100; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final olderPage = [
        for (var i = 0; i < 50; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      // A page of only hidden notices sits between, adding no entry.
      final hiddenPage = [
        for (var i = 0; i < 3; i++)
          _systemMsg(
            id: 'join$i',
            payload: {
              'type': 'member_joined',
              'actor': 'user$i',
              'target': 'user$i',
            },
            createdAt: 1049,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        newestPage,
        olderPages: [hiddenPage, olderPage],
      );
      final channelsNotifier = _FakeChannelsNotifier(
        [_testChannel],
        observedUnread: {
          _channelId: [
            makeObservedUnreadEvent(
              id: 'msg21',
              createdAt: 1021,
              rootId: null,
              highPriority: false,
              channelType: 'stream',
              isThreadedReply: false,
            ),
          ],
        },
      );
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1020},
          version: 0,
          forcedUnreadContexts: {'msg:msg75': _channelId},
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          channelsNotifier: channelsNotifier,
          readStateNotifier: readState,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 2);
      await tester.tap(
        find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
      );
      await tester.pumpAndSettle();
      expect(findRichText('Message 21'), findsOneWidget);
      expect(findRichText('Message 75'), findsNothing);
    });

    testWidgets('targets the oldest message-level forced unread', (
      tester,
    ) async {
      final messages = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 2000},
          version: 0,
          forcedUnreadContexts: {
            'msg:msg20': _channelId,
            'msg:msg5': _channelId,
          },
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          readStateNotifier: readState,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
      );
      await tester.pumpAndSettle();

      expect(findRichText('Message 5'), findsOneWidget);
      expect(findRichText('Message 20'), findsNothing);
    });

    testWidgets('ignores newer events absent from observed unread state', (
      tester,
    ) async {
      final messages = [
        _textMsg(
          id: 'read-message',
          pubkey: 'alice',
          content: 'Already read',
          createdAt: 1000,
        ),
        _textMsg(
          id: 'self-message',
          pubkey: 'self',
          content: 'My own newer message',
          createdAt: 1100,
        ),
        _systemMsg(
          id: 'system-message',
          payload: const {'type': 'channel_created'},
          createdAt: 1200,
        ),
      ];
      final readState = _SynchronousReadStateNotifier(
        const ReadStateState(
          isReady: true,
          pubkey: 'self',
          contexts: {_channelId: 1000},
          version: 0,
        ),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          readStateNotifier: readState,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
        findsNothing,
      );
    });

    testWidgets('existing Solo with no agent keeps its landscape picker', (
      tester,
    ) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(844, 390);

      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        _buildTestable(personalChat: true, messages: [], members: []),
      );
      await tester.pumpAndSettle();
      final header = tester.element(find.byType(FrostedAppBar));
      await tester.tap(find.byKey(const ValueKey('collapsed-composer-input')));
      await tester.pumpAndSettle();
      final field = find.byType(TextField).first;
      for (final keyboard in [224.0, 273.0]) {
        tester.view.viewInsets = FakeViewPadding(bottom: keyboard);
        await tester.enterText(field, 'Sounds good');
        await tester.pumpAndSettle();
        final editor = find.byType(EditableText).first;
        await tester.tapAt(
          tester.getRect(editor).centerLeft + const Offset(1, 0),
        );
        expect(
          tester.widget<EditableText>(editor).controller.selection.extentOffset,
          0,
        );
        expect(find.byType(FrostedAppBar), findsNothing);
        expect(
          tester.element(find.byType(FrostedAppBar, skipOffstage: false)),
          same(header),
        );
        expect(find.byTooltip('Send').hitTestable(), findsOneWidget);
      }
      void pressSend() => tester
          .widget<IosGlassNavigationButton>(
            find.byWidgetPredicate(
              (w) => w is IosGlassNavigationButton && w.semanticLabel == 'Send',
            ),
          )
          .onPressed!();
      pressSend();
      await tester.pumpAndSettle();
      final picker = find.byType(MeAssistantPickerSheet);
      expect(picker, findsOneWidget);
      Navigator.of(tester.element(picker)).pop();
      await tester.pumpAndSettle();
      if (find.byType(TextField).evaluate().isEmpty) {
        await tester.tap(
          find.byKey(const ValueKey('collapsed-composer-input')),
        );
        await tester.pumpAndSettle();
      }
      expect(tester.widget<TextField>(field).controller!.text, 'Sounds good');
      tester.view.viewInsets = FakeViewPadding.zero;
      await tester.pumpAndSettle();
      expect(tester.element(find.byType(FrostedAppBar)), same(header));

      final queue = find.byType(SoloFollowUps);
      final store = ProviderScope.containerOf(
        tester.element(queue),
      ).read(soloQueueStore(tester.widget<SoloFollowUps>(queue).scope));
      store.rows.add({
        'text': 'Queued follow-up',
        'agent': 'departed-agent',
        'mentions': <String>[],
        'media': <List<String>>[],
      });
      store.changed();
      await tester.pumpAndSettle();
      await tester.tap(find.text('Queued follow-up'));
      await tester.pumpAndSettle();
      await tester.enterText(field, 'Revised follow-up');
      await tester.pumpAndSettle();
      pressSend();
      await tester.pumpAndSettle();
      expect(picker, findsNothing);
      expect(store.editing, isNull);
      expect(store.rows.single['text'], 'Revised follow-up');
      expect(store.rows.single['agent'], 'departed-agent');

      for (final text in ['Second follow-up', 'Third follow-up']) {
        store.rows.add({...store.rows.first, 'text': text});
      }
      store.changed();
      await tester.pumpAndSettle();
      final collapsed = find.byKey(const ValueKey('collapsed-composer-input'));
      if (collapsed.evaluate().isNotEmpty) await tester.tap(collapsed);
      await tester.pumpAndSettle();
      await tester.enterText(field, 'Next message');
      for (final height in [224.0, 273.0]) {
        tester.view.viewInsets = FakeViewPadding(bottom: height);
        await tester.pumpAndSettle();
        final send = find.byTooltip('Send');
        expect(tester.getRect(send).bottom, lessThanOrEqualTo(390 - height));
        expect(send.hitTestable(), findsOneWidget);
      }
      pressSend();
      await tester.pumpAndSettle();
      expect(picker, findsOneWidget);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    for (final (size, inset) in [
      (const Size(667, 375), 0.0),
      (const Size(800, 500), 200.0),
      (const Size(1024, 596), 336.0),
    ]) {
      testWidgets('long landscape draft stays below the header at $size', (
        tester,
      ) async {
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        tester.view.physicalSize = size;
        tester.view.viewInsets = FakeViewPadding(bottom: inset);
        await tester.pumpWidget(_buildTestable(messages: []));
        await tester.pumpAndSettle();
        final collapsed = find.byKey(
          const ValueKey('collapsed-composer-input'),
        );
        if (collapsed.evaluate().isNotEmpty) await tester.tap(collapsed);
        await tester.pumpAndSettle();
        await tester.enterText(
          find.byType(TextField).first,
          'long draft ' * 85,
        );
        await tester.pumpAndSettle();
        final editor = find.byType(EditableText).first;
        final header = find.byType(FrostedAppBar).last;
        expect(
          tester.getRect(editor).top,
          greaterThanOrEqualTo(tester.getRect(header).bottom),
        );
        expect(find.byTooltip('Send').hitTestable(), findsOneWidget);
      }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));
    }

    for (final host in ['channel', 'thread', 'forum']) {
      testWidgets(
        'landscape keyboard leaves the $host draft caret and Send reachable',
        (tester) async {
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = const Size(844, 390);
          addTearDown(tester.view.reset);
          final messages = [
            _textMsg(
              id: 'root',
              pubkey: 'author',
              content: 'Opening post',
              createdAt: 1,
            ),
          ];
          final timeline = formatTimeline(messages, currentPubkey: 'self');
          await tester.pumpWidget(
            _buildTestable(
              messages: messages,
              channel: host == 'forum'
                  ? Channel.fromJson({
                      ..._testChannel.toJson(),
                      'channel_type': 'forum',
                    })
                  : null,
              home: host == 'thread'
                  ? ThreadDetailPage(
                      threadHead: timeline.first,
                      allMessages: timeline,
                      channelId: _channelId,
                      currentPubkey: null,
                      isMember: true,
                      isArchived: false,
                    )
                  : null,
            ),
          );
          await tester.pumpAndSettle();
          if (host == 'forum') {
            await tester.tap(find.byTooltip('New post'));
            await tester.pumpAndSettle();
          }
          await tester.tap(
            find.byKey(const ValueKey('collapsed-composer-input')),
          );
          await tester.pumpAndSettle();
          final header = tester.element(find.byType(FrostedAppBar).last);
          final field = find.byType(TextField).first;
          for (final withPhoto in [false, true]) {
            if (withPhoto) {
              tester
                  .widget<TextField>(field)
                  .contentInsertionConfiguration!
                  .onContentInserted(
                    KeyboardInsertedContent(
                      mimeType: 'image/png',
                      uri: 'content://clipboard/photo.png',
                      data: _transparentPng,
                    ),
                  );
              await tester.pumpAndSettle();
              expect(find.byTooltip('Remove attachment'), findsOneWidget);
            }
            for (final inset in [210.0, 224.0, 273.0]) {
              await tester.enterText(field, 'Sounds good');
              tester.view.viewInsets = FakeViewPadding(bottom: inset);
              await tester.pumpAndSettle();
              expect(header.mounted, isTrue);
              expect(
                find.byType(FrostedAppBar).evaluate(),
                isNot(contains(header)),
              );
              final editor = find.byType(EditableText).first;
              await tester.tapAt(
                tester.getRect(editor).centerLeft + const Offset(1, 0),
              );
              await tester.pumpAndSettle();
              expect(
                tester
                    .widget<EditableText>(editor)
                    .controller
                    .selection
                    .extentOffset,
                0,
              );
              expect(find.byTooltip('Send').hitTestable(), findsOneWidget);
            }
          }
          tester.view.viewInsets = FakeViewPadding.zero;
          await tester.pumpAndSettle();
          expect(find.byType(FrostedAppBar).evaluate(), contains(header));
        },
        variant: TargetPlatformVariant.only(TargetPlatform.iOS),
      );
    }

    testWidgets(
      'keeps the followed tail anchored through composer and keyboard resize',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);
        addTearDown(tester.view.reset);

        final messages = [
          for (var i = 0; i < 20; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: i.isEven ? 'alice' : 'bob',
              content: 'Message $i',
              createdAt: 1000 + i * 1000,
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: messages,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final latestMessage = find.byKey(
          const ValueKey('channel-message-group-msg19'),
        );
        final composerDock = find.byKey(
          const ValueKey('channel-composer-dock'),
        );
        final compactDockHeight = tester.getSize(composerDock).height;

        expect(latestMessage, findsOneWidget);
        expect(
          tester.getBottomLeft(latestMessage).dy,
          closeTo(tester.getTopLeft(composerDock).dy, 1),
        );

        await tester.tap(find.text('Message'));
        for (var frame = 0; frame < 15; frame += 1) {
          await tester.pump(const Duration(milliseconds: 16));
          expect(
            find.byKey(const ValueKey('channel-jump-to-latest')),
            findsNothing,
            reason:
                'Composer expansion must not expose Latest while tail-follow '
                'layout catches up.',
          );
        }
        await tester.pumpAndSettle();

        expect(
          tester.getSize(composerDock).height,
          defaultTargetPlatform == TargetPlatform.iOS
              ? greaterThan(compactDockHeight)
              : equals(compactDockHeight),
        );
        expect(
          tester.getBottomLeft(latestMessage).dy,
          closeTo(tester.getTopLeft(composerDock).dy, 1),
        );
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsNothing,
        );

        for (final inset in const [80.0, 160.0, 240.0, 300.0]) {
          tester.view.viewInsets = FakeViewPadding(bottom: inset);
          await tester.pump(const Duration(milliseconds: 16));
          expect(
            find.byKey(const ValueKey('channel-jump-to-latest')),
            findsNothing,
            reason:
                'IME inset frames must not expose Latest while the followed '
                'tail is being realigned.',
          );
        }
        await tester.pump(androidImeMetricsSettleDelay);
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsNothing,
          reason:
              'Latest must stay hidden when settled IME padding is applied.',
        );
        await tester.pumpAndSettle();

        expect(latestMessage, findsOneWidget);
        expect(
          tester.getBottomLeft(latestMessage).dy,
          closeTo(tester.getTopLeft(composerDock).dy, 1),
        );
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsNothing,
        );
        if (defaultTargetPlatform == TargetPlatform.iOS) {
          final originalBottom = tester.getBottomLeft(latestMessage).dy;
          await tester.tap(find.byTooltip('Add attachment'));
          await tester.pump();
          for (var frame = 0; frame < 14; frame++) {
            await tester.pump(const Duration(milliseconds: 16));
            expect(
              tester.getBottomLeft(latestMessage).dy,
              closeTo(originalBottom, 1),
              reason:
                  'Opening the native attachment menu must not shift the followed messages.',
            );
          }
          await tester.tap(find.byType(TextField).first);
          for (var frame = 0; frame < 14; frame++) {
            await tester.pump(const Duration(milliseconds: 16));
            expect(
              tester.getBottomLeft(latestMessage).dy,
              closeTo(originalBottom, 1),
            );
          }
        }
      },
      variant: TargetPlatformVariant({
        TargetPlatform.android,
        TargetPlatform.iOS,
      }),
    );

    testWidgets(
      'seeds an already-visible Android keyboard into the channel tail layout',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        try {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          tester.view.viewPadding = const FakeViewPadding(bottom: 24);
          tester.view.viewInsets = const FakeViewPadding(bottom: 300);
          addTearDown(tester.view.reset);

          final messages = [
            for (var i = 0; i < 20; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: i == 19
                    ? List.filled(8, 'Tall latest message').join('\n')
                    : 'Message $i',
                createdAt: 1000 + i,
              ),
          ];

          await tester.pumpWidget(
            _buildTestable(
              messages: messages,
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              },
            ),
          );
          await tester.pumpAndSettle();

          final latestMessage = find.byKey(
            const ValueKey('channel-message-group-msg19'),
          );
          final composerDock = find.byKey(
            const ValueKey('channel-composer-dock'),
          );
          expect(latestMessage, findsOneWidget);
          expect(
            tester.getBottomLeft(latestMessage).dy,
            closeTo(tester.getTopLeft(composerDock).dy, 1),
          );
          expect(
            find.byKey(const ValueKey('channel-jump-to-latest')),
            findsNothing,
          );
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    testWidgets('keeps a short followed tail flush through composer resize', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      addTearDown(tester.view.reset);

      final messages = [
        for (var i = 0; i < 3; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final latestMessage = find.byKey(
        const ValueKey('channel-message-group-msg2'),
      );
      final composerDock = find.byKey(const ValueKey('channel-composer-dock'));

      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();

      expect(
        tester.getBottomLeft(latestMessage).dy,
        closeTo(tester.getTopLeft(composerDock).dy, 1),
      );
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsNothing,
      );
    });

    testWidgets(
      'does not realign a user-detached timeline on keyboard resize',
      (tester) async {
        tester.view.physicalSize = const Size(400, 600);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);
        addTearDown(tester.view.reset);

        final messages = [
          for (var i = 0; i < 40; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: 'alice',
              content: 'Message $i',
              createdAt: 1000 + i,
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: messages,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final messageList = find.byKey(const ValueKey('channel-message-list'));
        await tester.drag(messageList, const Offset(0, 300));
        await tester.pumpAndSettle();

        expect(findRichText('Message 39'), findsNothing);
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsOneWidget,
        );

        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        expect(findRichText('Message 39'), findsNothing);
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsOneWidget,
        );
        final positions = tester
            .widget<ScrollablePositionedList>(messageList)
            .itemPositionsNotifier!
            .itemPositions
            .value;
        expect(
          positions.any(
            (position) =>
                position.index == 0 && position.itemLeadingEdge.abs() < 0.01,
          ),
          isFalse,
        );
      },
    );

    testWidgets('can jump back to latest after a non-drag user scroll', (
      tester,
    ) async {
      final initialMessages = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(initialMessages);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final messageList = find.byKey(const ValueKey('channel-message-list'));
      final messageListElement = tester.element(messageList);
      UserScrollNotification(
        metrics: FixedScrollMetrics(
          minScrollExtent: 0,
          maxScrollExtent: 100,
          pixels: 0,
          viewportDimension: 100,
          axisDirection: AxisDirection.down,
          devicePixelRatio: 1,
        ),
        context: messageListElement,
        direction: ScrollDirection.reverse,
      ).dispatch(messageListElement);
      final listView = tester.widget<ScrollablePositionedList>(messageList);
      listView.itemScrollController!.jumpTo(index: 39);
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsOneWidget,
      );
      final latestSurfaceFinder = find.byKey(
        const ValueKey('channel-jump-to-latest-surface'),
      );
      final latestSurface = tester.widget<Container>(latestSurfaceFinder);
      final latestDecoration = latestSurface.decoration! as BoxDecoration;
      expect(latestDecoration.shape, BoxShape.circle);
      expect(
        latestDecoration.color,
        AppTheme.light().colorScheme.surface.withValues(alpha: 0.72),
      );
      expect(
        (latestDecoration.border! as Border).top.color,
        AppTheme.light().colorScheme.onSurface.withValues(alpha: 0.08),
      );
      expect(
        tester.getSize(find.byKey(const ValueKey('channel-jump-to-latest'))),
        const Size.square(Grid.xl),
      );
      expect(
        tester
            .getCenter(find.byKey(const ValueKey('channel-jump-to-latest')))
            .dx,
        closeTo(tester.getCenter(messageList).dx, 0.1),
      );
      expect(
        tester
                .getTopLeft(find.byKey(const ValueKey('channel-composer-dock')))
                .dy -
            tester
                .getBottomRight(
                  find.byKey(const ValueKey('channel-jump-to-latest')),
                )
                .dy,
        closeTo(Grid.xs, 0.1),
      );
      final latestSwitcher = tester.widget<AnimatedSwitcher>(
        find.byKey(const ValueKey('channel-jump-to-latest-switcher')),
      );
      expect(latestSwitcher.duration, const Duration(milliseconds: 180));
      expect(latestSwitcher.reverseDuration, const Duration(milliseconds: 160));
      expect(latestSwitcher.switchInCurve, Curves.easeOutCubic);
      expect(latestSwitcher.switchOutCurve, Curves.easeInCubic);
      final latestScaleTransition = tester.widget<ScaleTransition>(
        find.descendant(
          of: find.byKey(const ValueKey('channel-jump-to-latest-switcher')),
          matching: find.byType(ScaleTransition),
        ),
      );
      expect(latestScaleTransition.alignment, Alignment.bottomCenter);
      final visualAnchor = tester.widget<Align>(
        find.byKey(const ValueKey('channel-jump-to-latest-visual-anchor')),
      );
      expect(visualAnchor.alignment, Alignment.bottomCenter);
      expect(tester.getSize(latestSurfaceFinder), const Size.square(Grid.lg));
      expect(
        tester.getBottomRight(latestSurfaceFinder).dy,
        closeTo(
          tester
              .getBottomRight(
                find.byKey(const ValueKey('channel-jump-to-latest')),
              )
              .dy,
          0.1,
        ),
      );
      expect(find.text('Latest'), findsNothing);
      expect(find.byIcon(BuzzIcons.arrowDown), findsOneWidget);
      for (final container in tester.widgetList<Container>(
        find.descendant(
          of: find.byKey(const ValueKey('channel-jump-to-latest')),
          matching: find.byType(Container),
        ),
      )) {
        if (container.decoration case final BoxDecoration decoration) {
          expect(decoration.boxShadow, anyOf(isNull, isEmpty));
        }
      }
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('channel-jump-to-latest')),
          matching: find.byType(BackdropFilter),
        ),
        findsOneWidget,
      );

      messagesNotifier.setMessages([
        ...initialMessages,
        _textMsg(
          id: 'newest',
          pubkey: 'alice',
          content: 'Newest live update',
          createdAt: 2000,
        ),
      ]);
      await tester.pump();

      expect(findRichText('Newest live update'), findsNothing);
      await tester.tap(find.byKey(const ValueKey('channel-jump-to-latest')));
      await tester.pump();

      ScaleTransition exitingScaleTransition() {
        return tester.widget<ScaleTransition>(
          find.ancestor(
            of: find.byKey(const ValueKey('channel-jump-to-latest')),
            matching: find.byType(ScaleTransition),
          ),
        );
      }

      for (var frame = 0; frame < 60; frame += 1) {
        await tester.pump(const Duration(milliseconds: 16));
        if (exitingScaleTransition().scale.status == AnimationStatus.reverse) {
          break;
        }
      }
      expect(exitingScaleTransition().scale.status, AnimationStatus.reverse);
      await tester.pump(const Duration(milliseconds: 120));

      final collapsedScaleTransition = exitingScaleTransition();
      expect(collapsedScaleTransition.alignment, Alignment.bottomCenter);
      expect(collapsedScaleTransition.scale.value, lessThan(0.1));

      await tester.pumpAndSettle();

      expect(findRichText('Newest live update'), findsOneWidget);
      final latestMessage = find.byKey(
        const ValueKey('channel-message-group-newest'),
      );
      final composerDock = find.byKey(const ValueKey('channel-composer-dock'));
      expect(
        tester.getBottomLeft(latestMessage).dy,
        closeTo(tester.getTopLeft(composerDock).dy, 1),
      );
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsNothing,
      );
    });

    for (final dark in [false, true]) {
      for (final thread in [false, true]) {
        testWidgets(
          'own bubble colors survive profile reloads dark=$dark thread=$thread',
          (tester) async {
            final events = [
              _textMsg(
                id: 'own-color',
                pubkey: 'self',
                content: 'My message',
                createdAt: 2000,
              ),
              _textMsg(
                id: 'other-color',
                pubkey: 'other',
                content: 'Their message',
                createdAt: 2001,
              ),
            ];
            final profile = _MutableColorProfileNotifier();
            final timeline = formatTimeline(events, currentPubkey: 'self');
            await tester.pumpWidget(
              _buildTestable(
                messages: events,
                profileNotifier: profile,
                signingPubkey: 'SELF',
                darkTheme: dark,
                home: thread
                    ? ThreadDetailPage(
                        threadHead: timeline.first,
                        allMessages: timeline,
                        channelId: _channelId,
                        currentPubkey: null,
                        isMember: true,
                        isArchived: false,
                      )
                    : null,
              ),
            );
            await tester.pumpAndSettle();
            Color ownColor() => tester
                .widget<LocalSendBubbleSurface>(
                  find
                      .descendant(
                        of: find
                            .ancestor(
                              of: findRichText('My message'),
                              matching: find.byType(MessageContent),
                            )
                            .first,
                        matching: find.byType(LocalSendBubbleSurface),
                      )
                      .first,
                )
                .color;
            final container = ProviderScope.containerOf(
              tester.element(find.byType(MessageContent).first),
            );
            final subscription = container.listen(profileProvider, (_, _) {});
            addTearDown(subscription.close);
            final expected =
                (dark ? AppTheme.dark() : AppTheme.light()).colorScheme.primary;
            expect(ownColor(), expected);
            for (final state in <AsyncValue<UserProfile?>>[
              const AsyncLoading(),
              AsyncError(StateError('Profile unavailable'), StackTrace.current),
              const AsyncData(null),
              const AsyncData(
                UserProfile(pubkey: 'other', displayName: 'Stale profile'),
              ),
              const AsyncData(UserProfile(pubkey: 'self', displayName: 'Self')),
            ]) {
              profile.setProfileState(state);
              await tester.pump();
              expect(ownColor(), expected);
            }
            await tester.pumpAndSettle();
          },
        );
      }
    }

    for (final platform in [TargetPlatform.iOS, TargetPlatform.android]) {
      for (final multiline in [false, true]) {
        testWidgets(
          'outgoing group hides avatars throughout a local send: $platform, multiline=$multiline',
          (tester) async {
            final previousPlatform = debugDefaultTargetPlatformOverride;
            debugDefaultTargetPlatformOverride = platform;
            try {
              tester.view.physicalSize = const Size(400, 800);
              tester.view.devicePixelRatio = 1;
              addTearDown(tester.view.reset);
              final initial = [
                _textMsg(
                  id: 'first',
                  pubkey: 'self',
                  content: 'First message',
                  createdAt: 2000,
                ),
              ];
              final notifier = _FakeMessagesNotifier(initial);
              await tester.pumpWidget(
                _buildTestable(
                  messages: const [],
                  messagesNotifier: notifier,
                  users: const {
                    'self': UserProfile(pubkey: 'self', displayName: 'Self'),
                  },
                ),
              );
              await tester.pumpAndSettle();
              Finder avatar(String id) => find.descendant(
                of: find.byKey(ValueKey('message-row-$id')),
                matching: find.byType(AvatarImage),
              );
              expect(avatar('first'), findsNothing);
              final container = ProviderScope.containerOf(
                tester.element(find.byType(ChannelDetailPage)),
              );
              container
                  .read(localMessageSendAnimationProvider(_channelId).notifier)
                  .mark('second');
              notifier.setMessages([
                ...initial,
                _textMsg(
                  id: 'second',
                  pubkey: 'self',
                  content: multiline
                      ? 'Second message\nwith more lines\nand more text'
                      : 'Second message',
                  createdAt: 2001,
                ),
              ]);
              for (var frame = 0; frame < 32; frame++) {
                await tester.pump(const Duration(milliseconds: 16));
                expect(
                  avatar('first'),
                  findsNothing,
                  reason: 'first avatar frame $frame',
                );
                expect(
                  avatar('second'),
                  findsNothing,
                  reason: 'second avatar frame $frame',
                );
              }
              await tester.pumpAndSettle();
              expect(avatar('second'), findsNothing);
            } finally {
              debugDefaultTargetPlatformOverride = previousPlatform;
            }
          },
        );
      }
    }

    testWidgets(
      'a same-second local send follows its inserted row when the tail ID stays unchanged',
      (tester) async {
        tester.view.physicalSize = const Size(400, 600);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final initialMessages = [
          for (var i = 0; i < 39; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: 'alice',
              content: 'Message $i',
              createdAt: 1000 + i,
            ),
          _textMsg(
            id: 'z-final',
            pubkey: 'alice',
            content: List.filled(20, 'Tall final message').join('\n'),
            createdAt: 2000,
          ),
        ];
        final messagesNotifier = _FakeMessagesNotifier(initialMessages);

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final messageList = find.byKey(const ValueKey('channel-message-list'));
        await tester.drag(messageList, const Offset(0, 300));
        await tester.pumpAndSettle();
        expect(findRichText('My same-second send'), findsNothing);

        final localSend = _textMsg(
          id: 'a-local',
          pubkey: 'self',
          content: 'My same-second send',
          createdAt: 2000,
        );
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ChannelDetailPage)),
        );
        container
            .read(localMessageSendAnimationProvider(_channelId).notifier)
            .mark(localSend.id);
        messagesNotifier.setMessages([...initialMessages, localSend]);
        await tester.pumpAndSettle();

        expect(findRichText('My same-second send'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsNothing,
        );
      },
    );

    testWidgets(
      'Latest reveals the channel tail while the Android keyboard stays open',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        try {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          tester.view.viewPadding = const FakeViewPadding(bottom: 24);
          addTearDown(tester.view.reset);

          final messages = [
            for (var i = 0; i < 40; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i',
                createdAt: 1000 + i,
              ),
          ];

          await tester.pumpWidget(
            _buildTestable(
              messages: messages,
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              },
            ),
          );
          await tester.pumpAndSettle();

          await tester.tap(find.text('Message'));
          await tester.pump();
          tester.view.viewInsets = const FakeViewPadding(bottom: 300);
          await tester.pump();
          await tester.pump(androidImeMetricsSettleDelay);
          await tester.pumpAndSettle();

          final textField = tester.widget<TextField>(find.byType(TextField));
          expect(textField.focusNode?.hasFocus, isTrue);

          final messageList = find.byKey(
            const ValueKey('channel-message-list'),
          );
          final messageListElement = tester.element(messageList);
          UserScrollNotification(
            metrics: FixedScrollMetrics(
              minScrollExtent: 0,
              maxScrollExtent: 100,
              pixels: 0,
              viewportDimension: 100,
              axisDirection: AxisDirection.down,
              devicePixelRatio: 1,
            ),
            context: messageListElement,
            direction: ScrollDirection.reverse,
          ).dispatch(messageListElement);
          tester
              .widget<ScrollablePositionedList>(messageList)
              .itemScrollController!
              .jumpTo(index: 39);
          await tester.pumpAndSettle();

          expect(
            find.byKey(const ValueKey('channel-jump-to-latest')),
            findsOneWidget,
          );

          await tester.tap(
            find.byKey(const ValueKey('channel-jump-to-latest')),
          );
          await tester.pumpAndSettle();

          final latestMessage = find.byKey(
            const ValueKey('channel-message-group-msg39'),
          );
          final composerDock = find.byKey(
            const ValueKey('channel-composer-dock'),
          );
          expect(latestMessage, findsOneWidget);
          expect(textField.focusNode?.hasFocus, isTrue);
          expect(
            tester.getBottomLeft(latestMessage).dy,
            closeTo(tester.getTopLeft(composerDock).dy, 1),
          );
          expect(
            find.byKey(const ValueKey('channel-jump-to-latest')),
            findsNothing,
          );
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    testWidgets(
      'keeps the Latest gap stable above the Android composer and keyboard',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.android;
        try {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          tester.view.viewPadding = const FakeViewPadding(bottom: 24);
          addTearDown(tester.view.reset);

          final initialMessages = [
            for (var i = 0; i < 40; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: 'Message $i',
                createdAt: 1000 + i,
              ),
          ];
          await tester.pumpWidget(
            _buildTestable(
              messages: initialMessages,
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              },
            ),
          );
          await tester.pumpAndSettle();

          final messageList = find.byKey(
            const ValueKey('channel-message-list'),
          );
          final messageListElement = tester.element(messageList);
          UserScrollNotification(
            metrics: FixedScrollMetrics(
              minScrollExtent: 0,
              maxScrollExtent: 100,
              pixels: 0,
              viewportDimension: 100,
              axisDirection: AxisDirection.down,
              devicePixelRatio: 1,
            ),
            context: messageListElement,
            direction: ScrollDirection.reverse,
          ).dispatch(messageListElement);
          tester
              .widget<ScrollablePositionedList>(messageList)
              .itemScrollController!
              .jumpTo(index: 39);
          await tester.pumpAndSettle();

          final latestSurface = find.byKey(
            const ValueKey('channel-jump-to-latest-surface'),
          );
          final composerDock = find.byKey(
            const ValueKey('channel-composer-dock'),
          );
          double latestGap() =>
              tester.getTopLeft(composerDock).dy -
              tester.getBottomLeft(latestSurface).dy;

          final collapsedGap = latestGap();
          expect(collapsedGap, closeTo(Grid.xs, 0.5));

          await tester.tap(find.text('Message'));
          await tester.pump();
          await tester.pump();
          tester.view.viewInsets = const FakeViewPadding(bottom: 300);
          await tester.pump();
          await tester.pump(androidImeMetricsSettleDelay);
          await tester.pumpAndSettle();

          expect(find.byType(TextField), findsOneWidget);
          expect(latestGap(), closeTo(collapsedGap, 0.5));
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    testWidgets(
      'pins the current day below the app bar after its divider scrolls away',
      (tester) async {
        tester.view.physicalSize = const Size(400, 600);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final firstDay =
            DateTime(2025, 1, 1, 12).toUtc().millisecondsSinceEpoch ~/ 1000;
        final messages = [
          for (var day = 0; day < 3; day += 1)
            for (var index = 0; index < 10; index += 1)
              _textMsg(
                id: 'day-$day-message-$index',
                pubkey: 'alice',
                content: 'Day $day message $index',
                createdAt: firstDay + day * 86400 + index,
              ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: messages,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final messageList = find.byKey(const ValueKey('channel-message-list'));
        final list = tester.widget<ScrollablePositionedList>(messageList);
        list.itemScrollController!.jumpTo(index: 14, alignment: 0.8);
        await tester.pumpAndSettle();

        final stickyHeader = find.byKey(
          const ValueKey('channel-sticky-date-header'),
        );
        final scaffold = tester.widget<FrostedScaffold>(
          find
              .ancestor(
                of: stickyHeader,
                matching: find.byType(FrostedScaffold),
              )
              .first,
        );
        expect(scaffold.foreground, isNotNull);
        expect(
          find.descendant(
            of: find.byWidget(scaffold.foreground!),
            matching: stickyHeader,
          ),
          findsOneWidget,
        );
        expect(
          find.descendant(
            of: find.byWidget(scaffold.body),
            matching: stickyHeader,
          ),
          findsNothing,
        );

        final stickySurface = find.byKey(
          const ValueKey('channel-sticky-date-header-surface'),
        );
        expect(stickyHeader, findsOneWidget);
        expect(stickySurface, findsOneWidget);
        expect(
          find.descendant(
            of: stickyHeader,
            matching: find.text(formatDayHeading(firstDay + 86400)),
          ),
          findsOneWidget,
        );
        expect(
          tester.getTopLeft(stickySurface).dy,
          closeTo(
            frostedAppBarHeight(
                  tester.element(stickyHeader),
                  bottomHeight: Grid.xxs,
                  titleContentHeight: tester
                      .widget<FrostedAppBar>(find.byType(FrostedAppBar).first)
                      .titleContentHeight,
                ) +
                Grid.twelve,
            1,
          ),
        );
        expect(
          find.descendant(
            of: stickyHeader,
            matching: find.byType(BackdropFilter),
          ),
          findsOneWidget,
        );
        final floatingOpacity = find
            .descendant(
              of: stickyHeader,
              matching: find.byType(AnimatedOpacity),
            )
            .first;
        expect(tester.widget<AnimatedOpacity>(floatingOpacity).opacity, 0);
        await tester.drag(messageList, const Offset(0, 60));
        await tester.pump();
        expect(tester.widget<AnimatedOpacity>(floatingOpacity).opacity, 1);
        await tester.pumpAndSettle();
        await tester.pump(const Duration(seconds: 1));
        expect(tester.widget<AnimatedOpacity>(floatingOpacity).opacity, 0);
      },
    );

    testWidgets(
      'keeps follow mode off while a tall newest message stays visible',
      (tester) async {
        tester.view.physicalSize = const Size(400, 600);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final tallMessage = List.generate(
          12,
          (index) => 'Newest message line $index',
        ).join('\n');
        final initialMessages = [
          for (var i = 0; i < 12; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: i.isEven ? 'alice' : 'bob',
              content: 'Message $i',
              createdAt: 1000 + i * 1000,
            ),
          _textMsg(
            id: 'tall-newest',
            pubkey: 'alice',
            content: tallMessage,
            createdAt: 20_000,
          ),
        ];
        final messagesNotifier = _FakeMessagesNotifier(initialMessages);

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final messageList = find.byKey(const ValueKey('channel-message-list'));
        await tester.drag(messageList, const Offset(0, 120));
        await tester.pumpAndSettle();

        expect(findRichText('Newest message line 0'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsNothing,
        );

        messagesNotifier.setMessages([
          ...initialMessages,
          _textMsg(
            id: 'newest-live',
            pubkey: 'alice',
            content: 'Newest live update',
            createdAt: 30_000,
          ),
        ]);
        await tester.pumpAndSettle();

        // Cache-extent mounting varies by platform, so assert the reversed
        // list's semantic boundary rather than whether item 0 is mounted.
        final positions = tester
            .widget<ScrollablePositionedList>(messageList)
            .itemPositionsNotifier!
            .itemPositions
            .value;
        expect(
          positions.any(
            (position) =>
                position.index == 0 && position.itemLeadingEdge.abs() < 0.01,
          ),
          isFalse,
        );
        expect(
          find.byKey(const ValueKey('channel-jump-to-latest')),
          findsOneWidget,
        );
      },
    );

    testWidgets('preserves an initial message deep-link position', (
      tester,
    ) async {
      final initialMessages = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: 'Message $i',
            createdAt: 1000 + i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(initialMessages);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          initialMessageId: 'msg5',
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText('Message 5'), findsOneWidget);
      expect(findRichText('Message 39'), findsNothing);
      expect(
        find.byKey(const ValueKey('channel-jump-to-latest')),
        findsOneWidget,
      );

      messagesNotifier.setMessages([
        ...initialMessages,
        _textMsg(
          id: 'newest',
          pubkey: 'alice',
          content: 'Newest live update',
          createdAt: 2000,
        ),
      ]);
      await tester.pumpAndSettle();

      expect(findRichText('Message 5'), findsOneWidget);
      expect(findRichText('Newest live update'), findsNothing);
    });

    testWidgets(
      'gives an initial deep link precedence over unread navigation',
      (tester) async {
        final initialMessages = [
          for (var i = 0; i < 40; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: 'alice',
              content: 'Message $i',
              createdAt: 1000 + i,
            ),
        ];
        final messagesNotifier = _FakeMessagesNotifier(initialMessages);
        final channelsNotifier = _FakeChannelsNotifier(
          [_testChannel],
          observedUnread: {
            _channelId: [
              makeObservedUnreadEvent(
                id: 'msg5',
                createdAt: 1005,
                rootId: null,
                highPriority: false,
                channelType: 'stream',
                isThreadedReply: false,
              ),
            ],
          },
        );
        final readState = _SynchronousReadStateNotifier(
          const ReadStateState(
            isReady: true,
            pubkey: 'self',
            contexts: {_channelId: 1004},
            version: 0,
          ),
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            channelsNotifier: channelsNotifier,
            readStateNotifier: readState,
            initialMessageId: 'msg20',
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        expect(findRichText('Message 20'), findsOneWidget);
        expect(findRichText('Message 5'), findsNothing);
        expect(
          find.byKey(const ValueKey('channel-jump-to-oldest-unread')),
          findsNothing,
        );
        expect(messagesNotifier.fetchOlderCalls, 0);
      },
    );

    testWidgets(
      'a small scroll before a deep-linked message\'s page arrives keeps '
      'the reader where they are',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        // The deep-link target lives in an older page that has not loaded yet.
        final messagesNotifier = _FakeMessagesNotifier([
          for (var i = 30; i < 60; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: 'alice',
              content: 'Message $i',
              createdAt: 1000 + i * 1000,
            ),
        ]);

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            initialMessageId: 'msg3',
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        // Small scrolls that keep the newest message visible, so isAtLatest
        // stays true while the scroll offset becomes non-zero. This lets a
        // later programmatic jumpTo dispatch ScrollEndNotification.
        //
        // Each drag must clear `kDragSlopDefault`; below it `tester.drag`
        // sends a single sub-slop move, which a message bubble now claims as
        // a tap and pushes the thread page over this list.
        for (final dy in const [30.0, 30.0, 30.0]) {
          await tester.drag(
            find.byKey(const ValueKey('channel-message-list')),
            Offset(0, dy),
          );
          await tester.pumpAndSettle();
        }

        // The older page containing the deep-link target arrives.
        messagesNotifier.setMessages([
          for (var i = 0; i < 60; i++)
            _textMsg(
              id: 'msg$i',
              pubkey: 'alice',
              content: 'Message $i',
              createdAt: 1000 + i * 1000,
            ),
        ]);
        await tester.pumpAndSettle();

        // The scroll took over, so the late target doesn't pull the reader.
        expect(findRichText('Message 3'), findsNothing);
        expect(findRichText('Message 59'), findsOneWidget);
      },
    );

    testWidgets(
      'keeps an older deep-linked message in view while history fills in '
      'below it, until the user scrolls',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        NostrEvent message(int i) => _textMsg(
          id: 'msg$i',
          pubkey: 'alice',
          content: i == 10 ? 'Target message' : 'Message $i',
          createdAt: 1000 + i * 1000,
        );
        // The target was fetched by ID; automatic paging fills the history
        // between it and the newest page, while a live message arrives.
        final messagesNotifier = _FakeMessagesNotifier(
          [message(10), for (var i = 60; i < 90; i++) message(i)],
          olderPages: [
            [for (var i = 40; i < 60; i++) message(i), message(90)],
            [for (var i = 11; i < 40; i++) message(i)],
          ],
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            initialMessageId: 'msg10',
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final target = findRichText('Target message');
        expect(messagesNotifier.fetchOlderCalls, greaterThan(0));
        expect(findRichText('Message 11'), findsOneWidget);
        final anchoredTop = tester.getRect(target).top;
        expect(anchoredTop, inInclusiveRange(0, 800));

        // Live posts alone move the target's index too; it stays where it was.
        final history = [for (var i = 10; i < 91; i++) message(i)];
        NostrEvent live(int i) => _textMsg(
          id: 'live$i',
          pubkey: 'alice',
          content: 'Live $i',
          createdAt: 100000 + i,
        );
        for (var i = 1; i <= 20; i++) {
          messagesNotifier.setMessages([
            ...history,
            for (var j = 0; j < i; j++) live(j),
          ]);
          await tester.pump();
          await tester.pump();
        }
        await tester.pumpAndSettle();
        expect(tester.getRect(target).top, moreOrLessEquals(anchoredTop));

        // Scrolling takes over: history arriving below the target afterwards
        // must not pull the list back to it.
        await tester.drag(
          find.byKey(const ValueKey('channel-message-list')),
          const Offset(0, -200),
        );
        await tester.pumpAndSettle();
        messagesNotifier.setMessages([
          message(10),
          for (var i = 0; i < 5; i++)
            _textMsg(
              id: 'late$i',
              pubkey: 'alice',
              content: 'Late $i',
              createdAt: 10500 + i,
            ),
          for (var i = 11; i < 91; i++) message(i),
          for (var j = 0; j < 20; j++) live(j),
        ]);
        await tester.pumpAndSettle();
        expect(
          target.evaluate().isEmpty ||
              tester.getRect(target).top < anchoredTop - 100,
          isTrue,
        );
      },
    );

    testWidgets(
      'an older deep-linked message above unloaded history does not page '
      'history in below it until the user scrolls',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        NostrEvent message(int i) => _textMsg(
          id: 'msg$i',
          pubkey: 'alice',
          content: i == 10 ? 'Target message' : 'Message $i',
          createdAt: 1000 + i * 1000,
        );
        // Search held the target; the history between it and the newest
        // page has not loaded.
        final messagesNotifier = _FakeMessagesNotifier(
          [message(10), for (var i = 160; i < 190; i++) message(i)],
          olderPages: [
            for (var page = 31; page > 2; page--)
              [for (var i = page * 5; i < page * 5 + 5; i++) message(i)],
          ],
        )..detachedTargets = {'msg10'};

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            initialMessageId: 'msg10',
            initialMessage: message(10),
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();
        expect(messagesNotifier.hintedEventIds, {'msg10'});

        // Pages would land below the target, so it isn't short history.
        expect(findRichText('Target message'), findsOneWidget);
        expect(messagesNotifier.fetchOlderCalls, 0);
        expect(find.text('Load earlier messages'), findsNothing);

        // Scrolling up to it still loads the history below it.
        await tester.drag(
          find.byKey(const ValueKey('channel-message-list')),
          const Offset(0, 300),
        );
        await tester.pumpAndSettle();
        expect(messagesNotifier.fetchOlderCalls, greaterThan(0));
        expect(findRichText('Target message'), findsOneWidget);

        // At the clamped top edge a drag moves nothing, yet still pages on.
        for (var drag = 0; drag < 6; drag++) {
          await tester.drag(
            find.byKey(const ValueKey('channel-message-list')),
            const Offset(0, 2000),
          );
          await tester.pumpAndSettle();
        }
        expect(messagesNotifier.reachedOldest, isTrue);
      },
    );

    for (final jump in [false, true]) {
      testWidgets(
        jump
            ? 'jump to latest wins over a page landing below a held '
                  'deep-linked message'
            : 'a live post while a page loads below a held deep-linked '
                  'message keeps holding it',
        (tester) async {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          addTearDown(tester.view.reset);

          NostrEvent message(int i) => _textMsg(
            id: 'msg$i',
            pubkey: 'alice',
            content: i == 10 ? 'Target message' : 'Message $i',
            createdAt: 1000 + i * 1000,
          );
          final messagesNotifier = _FakeMessagesNotifier(
            [message(10), for (var i = 60; i < 90; i++) message(i)],
            olderPages: [
              for (var page = 11; page > 3; page--)
                [for (var i = page * 5; i < page * 5 + 5; i++) message(i)],
            ],
          )..detachedTargets = {'msg10'};

          await tester.pumpWidget(
            _buildTestable(
              messages: const [],
              messagesNotifier: messagesNotifier,
              initialMessageId: 'msg10',
              initialMessage: message(10),
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              },
            ),
          );
          await tester.pumpAndSettle();

          final gate = messagesNotifier.olderGate = Completer<void>();
          await tester.drag(
            find.byKey(const ValueKey('channel-message-list')),
            const Offset(0, 300),
          );
          // The pending page keeps the loading row spinning.
          await tester.pump(const Duration(milliseconds: 500));
          expect(messagesNotifier.fetchOlderCalls, 1);

          messagesNotifier.olderGate = null;
          if (jump) {
            await tester.tap(
              find.byKey(const ValueKey('channel-jump-to-latest')),
            );
            await tester.pump();
            await tester.pump(const Duration(milliseconds: 50));
          } else {
            messagesNotifier.setMessages([
              message(10),
              for (var i = 60; i < 91; i++) message(i),
            ]);
            await tester.pump();
            await tester.pump();
          }
          gate.complete();
          await tester.pumpAndSettle();

          expect(
            findRichText('Message 89'),
            jump ? findsOneWidget : findsNothing,
          );
          expect(
            findRichText('Target message'),
            jump ? findsNothing : findsOneWidget,
          );
        },
      );
    }

    testWidgets(
      'short history waits for a reconnect re-read before paging older',
      (tester) async {
        NostrEvent message(int i) => _textMsg(
          id: 'msg$i',
          pubkey: 'alice',
          content: 'Message $i',
          createdAt: 1000 + i,
        );
        final messagesNotifier = _FakeMessagesNotifier(
          [for (var i = 20; i < 23; i++) message(i)],
          olderPages: [
            [for (var i = 10; i < 13; i++) message(i)],
          ],
        )..catchingUp = true;

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();
        expect(messagesNotifier.fetchOlderCalls, 0);
        expect(find.text('Load earlier messages'), findsNothing);

        messagesNotifier.finishCatchingUp();
        await tester.pumpAndSettle();
        expect(messagesNotifier.fetchOlderCalls, greaterThan(0));
        expect(findRichText('Message 10'), findsOneWidget);
      },
    );

    testWidgets(
      'a send before a deep-linked message arrives cancels the jump',
      (tester) async {
        tester.view.physicalSize = const Size(400, 600);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        NostrEvent message(int i) => _textMsg(
          id: 'msg$i',
          pubkey: 'alice',
          content: i == 10 ? 'Target message' : 'Message $i',
          createdAt: 1000 + i,
        );
        final newest = [for (var i = 20; i < 60; i++) message(i)];
        final messagesNotifier = _FakeMessagesNotifier(newest);
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            messagesNotifier: messagesNotifier,
            initialMessageId: 'msg10',
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final localSend = _textMsg(
          id: 'local',
          pubkey: 'self',
          content: 'My reply',
          createdAt: 2000,
        );
        ProviderScope.containerOf(
              tester.element(find.byType(ChannelDetailPage)),
            )
            .read(localMessageSendAnimationProvider(_channelId).notifier)
            .mark(localSend.id);
        messagesNotifier.setMessages([...newest, localSend]);
        await tester.pumpAndSettle();

        // The target's read lands after the reader has sent.
        messagesNotifier.setMessages([message(10), ...newest, localSend]);
        await tester.pumpAndSettle();
        expect(findRichText('Target message'), findsNothing);
        expect(findRichText('My reply'), findsOneWidget);
      },
    );

    for (final sameFrame in [false, true]) {
      testWidgets(
        'a local send follows the latest message after a deep link placed '
        'before history loaded (same frame: $sameFrame)',
        (tester) async {
          tester.view.physicalSize = const Size(400, 600);
          tester.view.devicePixelRatio = 1;
          addTearDown(tester.view.reset);

          final messages = [
            for (var i = 0; i < 40; i++)
              _textMsg(
                id: 'msg$i',
                pubkey: 'alice',
                content: i == 10 ? 'Target message' : 'Message $i',
                createdAt: 1000 + i,
              ),
          ];
          // The saved page places the target before relay history is ready.
          final messagesNotifier = _FakeMessagesNotifier(
            messages,
            hasLoadedMessages: false,
          );
          await tester.pumpWidget(
            _buildTestable(
              messages: const [],
              messagesNotifier: messagesNotifier,
              initialMessageId: 'msg10',
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
                'self': UserProfile(pubkey: 'self', displayName: 'Self'),
              },
            ),
          );
          await tester.pumpAndSettle();
          expect(findRichText('Target message'), findsOneWidget);

          if (!sameFrame) {
            messagesNotifier.setMessages(messages);
            await tester.pumpAndSettle();
          }
          final localSend = _textMsg(
            id: 'local',
            pubkey: 'self',
            content: 'My reply',
            createdAt: 2000,
          );
          ProviderScope.containerOf(
                tester.element(find.byType(ChannelDetailPage)),
              )
              .read(localMessageSendAnimationProvider(_channelId).notifier)
              .mark(localSend.id);
          messagesNotifier.setMessages([...messages, localSend]);
          await tester.pumpAndSettle();

          expect(findRichText('My reply'), findsOneWidget);
          expect(findRichText('Target message'), findsNothing);
        },
      );
    }

    testWidgets('groups consecutive messages from same author', (tester) async {
      final messages = [
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'First message',
          createdAt: 1000,
        ),
        _textMsg(
          id: 'msg2',
          pubkey: 'alice',
          content: 'Second message',
          createdAt: 1060, // within 5 min
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      // Author name should appear only once (grouped).
      expect(find.text('Alice'), findsOneWidget);
      expect(findRichText('First message'), findsOneWidget);
      expect(findRichText('Second message'), findsOneWidget);
    });

    testWidgets('shows author again after 5min gap', (tester) async {
      final messages = [
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'First',
          createdAt: 1000,
        ),
        _textMsg(
          id: 'msg2',
          pubkey: 'alice',
          content: 'Second',
          createdAt: 1400, // 6+ min later
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      // Author name appears twice since messages are >5min apart.
      expect(find.text('Alice'), findsNWidgets(2));
    });

    testWidgets('shows compact npub fallback when no profile', (tester) async {
      final messages = [
        _textMsg(
          id: 'msg1',
          pubkey:
              'abcdef0000000000000000000000000000000000000000000000000000000000',
          content: 'Hi',
          createdAt: 1000,
        ),
      ];

      await tester.pumpWidget(_buildTestable(messages: messages));
      await tester.pumpAndSettle();

      expect(findRichText('Hi'), findsOneWidget);
      // Should show the compact npub form of the author's public key
      expect(find.text('npub140x…etzk'), findsOneWidget);
    });
  });

  group('System messages', () {
    testWidgets('renders channel_created system event', (tester) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'channel_created', 'actor': 'alice'},
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Alice'), findsOneWidget);
      final createdAction = findRichText('created this conversation');
      expect(createdAction, findsOneWidget);
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('channel-message-list')),
          matching: find.byType(CircleAvatar),
        ),
        findsNothing,
      );
      final nameText = tester.widget<Text>(find.text('Alice'));
      expect(nameText.style?.fontSize, 12);
      expect(nameText.style?.fontWeight, FontWeight.w400);
      expect(
        find.byKey(const ValueKey('system-message-username-alice')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('system-message-timestamp-alice')),
        findsNothing,
      );
      final createdText = tester.widget<RichText>(createdAction);
      expect(
        effectiveFontSizeForText(createdText.text, 'created this conversation'),
        12,
      );
    });

    testWidgets(
      'huddle reactions attach to the card and open the shared tray',
      (tester) async {
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(id: 'huddle-tray', kind: EventKind.huddleStarted),
              _reaction(id: 'huddle-reaction', targetId: 'huddle-tray'),
            ],
          ),
        );
        await tester.pumpAndSettle();
        final tray = find.byKey(const ValueKey('combined-reaction-tray'));
        final card = find.byKey(const ValueKey('huddle-card-huddle-tray'));
        expect(tray, findsOneWidget);
        final avatar = find.descendant(
          of: find.byKey(const ValueKey('huddle-activity-huddle-tray')),
          matching: find.byType(AvatarImage),
        );
        expect(avatar, findsOneWidget);
        expect(
          tester.getRect(avatar).bottom,
          closeTo(tester.getRect(card).bottom, 0.01),
        );

        expect(tester.getRect(tray).top, lessThan(tester.getRect(card).bottom));
        expect(
          tester.getRect(tray).left,
          greaterThan(tester.getRect(card).left),
        );
        await tester.tap(tray);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('reaction-details-sheet')),
          findsOneWidget,
        );
      },
    );

    testWidgets('own ended huddle reclaims avatar space and aligns reactions', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          signingPubkey: 'alice',
          messages: [
            _huddleMsg(id: 'own-huddle', kind: EventKind.huddleStarted),
            _huddleMsg(
              id: 'own-ending',
              kind: EventKind.huddleEnded,
              createdAt: 1500,
            ),
            _reaction(id: 'own-huddle-reaction', targetId: 'own-huddle'),
          ],
        ),
      );
      await tester.pumpAndSettle();
      final card = tester.getRect(
        find.byKey(const ValueKey('huddle-card-own-huddle')),
      );
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('huddle-activity-own-huddle')),
          matching: find.byType(AvatarImage),
        ),
        findsNothing,
      );
      expect(find.text('Huddle ended'), findsOneWidget);
      expect(
        card.right,
        closeTo(
          tester
              .getRect(find.byKey(const ValueKey('huddle-activity-own-huddle')))
              .right,
          0.01,
        ),
      );
      final tray = tester.getRect(
        find.byKey(const ValueKey('combined-reaction-tray')),
      );
      expect(tray.right, lessThan(card.right));
      expect(tray.right, greaterThan(card.center.dx));
    });

    testWidgets('renders a compact huddle activity row', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [_huddleMsg(id: 'huddle-1', kind: EventKind.huddleStarted)],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText('started a huddle'), findsNothing);
      expect(find.text('Huddle ended'), findsOneWidget);
      final activity = find.byKey(const ValueKey('huddle-activity-huddle-1'));
      final avatar = find.descendant(
        of: activity,
        matching: find.byType(AvatarImage),
      );
      expect(avatar, findsOneWidget);
      expect(
        tester.getRect(avatar).right,
        lessThan(tester.getRect(find.text('Huddle ended')).left),
      );

      expect(
        find.descendant(
          of: find.byKey(const ValueKey('channel-message-list')),
          matching: find.byType(CircleAvatar),
        ),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('system-message-timestamp-alice')),
        findsNothing,
      );
    });

    testWidgets(
      'settings action discovers a Huddle outside the timeline window',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            huddleLifecycle: [
              _huddleMsg(
                id: 'off-window-huddle',
                kind: EventKind.huddleStarted,
                createdAt: now,
              ),
            ],
          ),
        );
        await tester.pumpAndSettle();

        expect(find.byTooltip('Open Huddle'), findsNothing);
        expect(find.text('Huddle in progress'), findsNothing);
        await tester.tap(
          find.byKey(const ValueKey('channel-header-settings-trigger')),
        );
        await tester.pumpAndSettle();
        await _scrollDetailsTo(tester, find.text('Open Huddle'));
      },
    );

    testWidgets(
      'Huddle card shows participants and freezes elapsed time when ended',
      (tester) async {
        await _loadPresenceFonts(tester);
        if (Platform.environment['PRESENCE_SCREENSHOTS'] != null) {
          await (FontLoader(
            'BuzzTabler',
          )..addFont(rootBundle.load('assets/fonts/TablerIcons.ttf'))).load();
        }
        final semantics = tester.ensureSemantics();
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final authority = 'f' * 64;
        final alice = 'a' * 64;
        final bob = 'b' * 64;
        final start = _huddleMsg(
          id: 'styled-huddle',
          kind: EventKind.huddleStarted,
          createdAt: now - 125,
        );
        NostrEvent participation(
          String key,
          String author,
          int kind, {
          int revision = 1,
          String admission = 'first',
        }) => NostrEvent(
          id: '$key-$kind-$revision',
          pubkey: author,
          createdAt: now - 120,
          kind: kind,
          tags: [
            ['h', _channelId],
            ['p', key],
          ],
          content: jsonEncode({
            'ephemeral_channel_id': _huddleChannelId,
            'roster_revision': revision,
            'admission_id': admission,
            'generation': '1',
          }),
          sig: '',
        );
        final history = [
          participation(alice, authority, EventKind.huddleParticipantJoined),
          participation(
            alice,
            authority,
            EventKind.huddleParticipantLeft,
            revision: 2,
          ),
          participation(
            alice,
            authority,
            EventKind.huddleParticipantJoined,
            revision: 3,
            admission: 'rejoin',
          ),
          participation(
            alice,
            authority,
            EventKind.huddleParticipantLeft,
            revision: 4,
          ),
          participation(bob, authority, EventKind.huddleParticipantJoined),
          participation(
            'c' * 64,
            'untrusted',
            EventKind.huddleParticipantJoined,
          ),
        ];
        final notifier = _FakeMessagesNotifier([start]);
        Widget page({
          bool ended = false,
          double scale = 1,
          bool dark = false,
        }) => RepaintBoundary(
          child: _buildTestable(
            messages: [
              start,
              if (ended)
                _huddleMsg(
                  id: 'styled-end',
                  kind: EventKind.huddleEnded,
                  createdAt: now + 10,
                ),
            ],
            messagesNotifier: notifier,
            darkTheme: dark,
            huddleLifecycle: history,
            huddleRelayAuthor: authority,
            textScaler: TextScaler.linear(scale),
            users: {
              alice: UserProfile(pubkey: alice, displayName: 'Alice'),
              bob: UserProfile(pubkey: bob, displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpWidget(page());
        await tester.pumpAndSettle();
        final card = find.byKey(const ValueKey('huddle-card-styled-huddle'));
        expect(
          find.descendant(of: card, matching: find.text('Huddle in progress')),
          findsOneWidget,
        );
        expect(
          find.byKey(ValueKey('huddle-card-avatar-$alice')),
          findsOneWidget,
        );
        expect(find.byKey(ValueKey('huddle-card-avatar-$bob')), findsOneWidget);
        expect(
          find.byKey(ValueKey('huddle-card-avatar-${'c' * 64}')),
          findsNothing,
        );
        expect(
          find.bySemanticsLabel('In this Huddle: Alice, Bob'),
          findsOneWidget,
        );
        expect(find.widgetWithText(FilledButton, 'Join'), findsOneWidget);
        expect(
          tester.getSize(find.widgetWithText(FilledButton, 'Join')).height,
          greaterThanOrEqualTo(48),
        );
        expect(find.text('Foreground voice Huddle'), findsNothing);
        await _capturePresence(tester, 'huddle-active');
        notifier.setMessages([
          start,
          _huddleMsg(
            id: 'styled-end',
            kind: EventKind.huddleEnded,
            createdAt: now + 10,
          ),
        ]);
        await tester.pumpAndSettle();
        expect(find.text('2:15'), findsOneWidget);
        expect(find.widgetWithText(FilledButton, 'View'), findsOneWidget);
        expect(
          find.descendant(of: card, matching: find.byIcon(BuzzIcons.phoneEnd)),
          findsOneWidget,
        );
        await tester.pump(const Duration(seconds: 3));
        expect(find.text('2:15'), findsOneWidget);
        await _capturePresence(tester, 'huddle-ended');
        await tester.pumpWidget(page(ended: true, scale: 2));
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        await _capturePresence(tester, 'huddle-large-text');
        await tester.pumpWidget(page(ended: true, dark: true));
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        await _capturePresence(tester, 'huddle-dark');
        await tester.pumpWidget(const SizedBox());
        semantics.dispose();
      },
    );

    testWidgets('offers Join for a recent desktop-started huddle', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'active-huddle',
              kind: EventKind.huddleStarted,
              createdAt: now,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Huddle in progress'), findsOneWidget);
      final join = tester.widget<FilledButton>(
        find.widgetWithText(FilledButton, 'Join'),
      );
      expect(join.onPressed, isNotNull);
    });

    testWidgets('disables a different Huddle card during an active call', (
      tester,
    ) async {
      const otherHuddleChannelId = '9d764100-fd8f-44cf-9c98-6d8fbd739b8c';
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'current-huddle',
              kind: EventKind.huddleStarted,
              pubkey: 'self',
              createdAt: now,
            ),
            _huddleMsg(
              id: 'other-huddle',
              kind: EventKind.huddleStarted,
              pubkey: 'alice',
              createdAt: now,
              ephemeralChannelId: otherHuddleChannelId,
            ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'self': UserProfile(pubkey: 'self', displayName: 'Self'),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => _HuddleTestTransport(),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('huddle-Join-$_huddleChannelId')),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
      await tester.pumpAndSettle();

      final otherJoin = tester.widget<FilledButton>(
        find.byKey(const ValueKey('huddle-Join-$otherHuddleChannelId')),
      );
      expect(otherJoin.onPressed, isNull);
    });

    testWidgets(
      'keeps expired Huddle history reachable without cached membership',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'expired-huddle',
                kind: EventKind.huddleStarted,
                createdAt: now - const Duration(hours: 2).inSeconds,
              ),
            ],
            users: {
              'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        expect(find.text('Huddle ended'), findsOneWidget);
        expect(find.widgetWithText(FilledButton, 'Join'), findsNothing);
        final ended = tester.widget<FilledButton>(
          find.widgetWithText(FilledButton, 'View'),
        );
        expect(ended.onPressed, isNotNull);
      },
    );

    testWidgets(
      'offers a new Huddle when a stale invitation is no longer joinable',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final relaySession = _ReconnectingRelaySession();
        var transportCount = 0;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'stale-huddle',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) {
              transportCount++;
              return _HuddleTestTransport(
                connectError: transportCount == 1
                    ? const HuddleTransportError(
                        code: HuddleTransportErrorCode.relayRejected,
                        message: 'not a member',
                      )
                    : null,
              );
            },
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        expect(
          find.text('This Huddle is no longer available.'),
          findsOneWidget,
        );
        expect(find.byTooltip('Start a new Huddle'), findsOneWidget);
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-retry')),
            matching: find.byIcon(BuzzIcons.refreshCw),
          ),
          findsNothing,
        );

        await tester.tap(find.byKey(const ValueKey('huddle-retry')));
        await tester.pumpAndSettle();

        expect(relaySession.publishedKinds.take(2), [
          9007,
          EventKind.huddleStarted,
        ]);
        expect(
          find.byKey(const ValueKey('huddle-mute-toggle')),
          findsOneWidget,
        );
        expect(find.byKey(const ValueKey('huddle-retry')), findsNothing);
      },
    );

    testWidgets(
      'offers a Settings recovery path instead of a blind retry after a '
      'microphone denial',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final media = _HuddleTestMedia(
          permission: HuddleMicrophonePermission.denied,
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'mic-denied-huddle',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        // A denied microphone must NOT surface the generic "Try again" that
        // deterministically fails again — only the Settings recovery path.
        expect(find.byTooltip('Try again'), findsNothing);
        expect(find.byTooltip('Open Settings'), findsOneWidget);
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-retry')),
            matching: find.byIcon(BuzzIcons.settings),
          ),
          findsOneWidget,
        );

        await tester.tap(find.byKey(const ValueKey('huddle-retry')));
        await tester.pumpAndSettle();

        expect(media.openSettingsCalls, 1);
      },
    );

    testWidgets('does not leave a stale Huddle card in a retry loop', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'stale-huddle-card',
              kind: EventKind.huddleStarted,
              pubkey: 'desktop',
              createdAt: now,
            ),
          ],
          users: const {
            'desktop': UserProfile(pubkey: 'desktop'),
            'self': UserProfile(pubkey: 'self'),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => _HuddleTestTransport(
            connectError: const HuddleTransportError(
              code: HuddleTransportErrorCode.relayRejected,
              message: 'not a member',
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
      await tester.pumpAndSettle();

      expect(find.widgetWithText(FilledButton, 'Retry'), findsNothing);
      expect(find.widgetWithText(FilledButton, 'Start new'), findsOneWidget);
      expect(find.byKey(const ValueKey('channel-huddle-button')), findsNothing);
      expect(find.byIcon(BuzzIcons.headphoneOff), findsNothing);
    });

    testWidgets('failed admission cannot publish Huddle leave lifecycle', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final relaySession = _ReconnectingRelaySession();
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'unavailable-huddle',
              kind: EventKind.huddleStarted,
              pubkey: 'desktop',
              createdAt: now,
            ),
          ],
          users: const {
            'desktop': UserProfile(pubkey: 'desktop'),
            'self': UserProfile(pubkey: 'self'),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          relaySessionNotifier: relaySession,
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => _HuddleTestTransport(
            connectError: const HuddleTransportError(
              code: HuddleTransportErrorCode.relayRejected,
              message: 'not a member',
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();

      await tester.tap(find.byKey(const ValueKey('huddle-leave')));
      await tester.pumpAndSettle();

      expect(relaySession.publishedKinds, isEmpty);
    });

    testWidgets('shows the flapping bee instead of an avatar while joining', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final connectGate = Completer<void>();
      final transport = _HuddleTestTransport(connectGate: connectGate.future);

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'loading-call-layout',
              kind: EventKind.huddleStarted,
              pubkey: 'desktop',
              createdAt: now,
            ),
          ],
          users: const {
            'desktop': UserProfile(pubkey: 'desktop'),
            'self': UserProfile(pubkey: 'self'),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => transport,
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pump();
      await tester.pump();

      final loadingBee = find.byKey(const ValueKey('huddle-loading-bee'));
      expect(loadingBee, findsOneWidget);
      expect(find.byType(FlappingBee), findsOneWidget);
      expect(tester.widget<FlappingBee>(loadingBee).width, 60);
      expect(find.bySemanticsLabel('Joining Huddle'), findsOneWidget);
      expect(
        find.byKey(const ValueKey('huddle-participant-avatar-self')),
        findsNothing,
      );
      final initialFlap = tester.widget<FlappingBee>(loadingBee).flapAmount;
      await tester.pump(const Duration(milliseconds: 120));
      expect(
        tester.widget<FlappingBee>(loadingBee).flapAmount,
        isNot(initialFlap),
      );

      connectGate.complete();
      await tester.pumpAndSettle();

      expect(loadingBee, findsNothing);
      expect(
        find.byKey(const ValueKey('huddle-participant-avatar-self')),
        findsOneWidget,
      );
    });

    testWidgets('shows response dots only until the agent starts speaking', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final typing = _FakeTypingNotifier([
        TypingEntry(
          pubkey: 'agent',
          expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
        ),
      ], channelId: _huddleChannelId);
      final transport = _HuddleTestTransport(
        peers: const {
          1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
          2: HuddlePeer(pubkey: 'agent', peerIndex: 2, epoch: 0),
        },
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'working-agent-call',
              kind: EventKind.huddleStarted,
              pubkey: 'self',
              createdAt: now,
            ),
          ],
          users: const {
            'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
            'self': UserProfile(pubkey: 'self', displayName: 'Self'),
          },
          members: [
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2025),
            ),
          ],
          loadChannelBotPubkeys: () async => const {'agent'},
          huddleTypingNotifier: typing,
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => transport,
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 500));
      await tester.pump(const Duration(milliseconds: 200));

      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('huddle-avatar-image-agent')),
        findsNothing,
      );
      expect(
        find.bySemanticsLabel('Pollen, preparing a response'),
        findsOneWidget,
      );
      // The preparing transition must be announced live. The outer avatar node
      // excludes descendant semantics, so it must itself become a live region.
      expect(
        tester
            .getSemantics(
              find.byKey(const ValueKey('huddle-participant-avatar-agent')),
            )
            .flagsCollection
            .isLiveRegion,
        isTrue,
      );
      final dotFinder = find.byKey(const ValueKey('bouncing-dot-2'));
      final initialDotOffset = tester
          .widget<Transform>(dotFinder)
          .transform
          .getTranslation()
          .y;
      await tester.pump(const Duration(milliseconds: 120));
      expect(
        tester.widget<Transform>(dotFinder).transform.getTranslation().y,
        isNot(initialDotOffset),
      );

      transport.emitRemoteAudio(peerIndex: 2);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('huddle-avatar-image-agent')),
        findsOneWidget,
      );
      expect(find.bySemanticsLabel('Pollen, speaking'), findsOneWidget);

      // A brief audio gap must not revive the waiting state while the same
      // working signal is still active.
      await tester.pump(const Duration(milliseconds: 650));
      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('huddle-avatar-image-agent')),
        findsOneWidget,
      );

      typing.setEntries(const []);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('huddle-avatar-image-agent')),
        findsOneWidget,
      );
    });

    testWidgets(
      'shows preparing indicator for a Huddle-only bot without a parent role',
      (tester) async {
        // Regression: a valid ephemeral Huddle bot with no parent bot role and
        // no directory identity must still enter the preparing state from its
        // Huddle typing. Classification must derive from authoritative
        // ephemeral Huddle bot membership, not parent-channel classification.
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final typing = _FakeTypingNotifier([
          TypingEntry(
            pubkey: 'agent',
            expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
          ),
        ], channelId: _huddleChannelId);
        final transport = _HuddleTestTransport(
          peers: const {
            1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
            2: HuddlePeer(pubkey: 'agent', peerIndex: 2, epoch: 0),
          },
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'huddle-only-working-agent-call',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
            // Bot membership is supplied ONLY through the ephemeral Huddle, and
            // deliberately not through the parent channel (`members`).
            huddleMembers: [
              ChannelMember(
                pubkey: 'agent',
                role: 'bot',
                joinedAt: DateTime(2025),
              ),
            ],
            huddleTypingNotifier: typing,
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 500));
        await tester.pump(const Duration(milliseconds: 200));

        expect(
          find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('huddle-avatar-image-agent')),
          findsNothing,
        );
        expect(
          find.bySemanticsLabel('Pollen, preparing a response'),
          findsOneWidget,
        );
      },
    );

    testWidgets(
      'keeps a record-only Huddle agent in the roster without audio',
      (tester) async {
        // After relay PR #8494 an agent without NIP-OA joins with role
        // `member`. After admission the roster shows audio peers plus agents,
        // so a record-only agent that is not on audio must still appear.
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final transport = _HuddleTestTransport(
          peers: const {1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0)},
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'record-only-quiet-agent-call',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
              'person': UserProfile(pubkey: 'person', displayName: 'Away'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
            huddleMembers: [
              ChannelMember(
                pubkey: 'agent',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
              ChannelMember(
                pubkey: 'person',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
            ],
            huddleRecordAgentPubkeys: const {'agent'},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        AvatarImage avatarIn(Finder owner) => tester.widget<AvatarImage>(
          find.descendant(of: owner, matching: find.byType(AvatarImage)),
        );
        final agentAvatar = find.byKey(
          const ValueKey('huddle-participant-avatar-agent'),
        );
        expect(agentAvatar, findsOneWidget);
        // The record makes it an agent, so it renders as one too.
        expect(avatarIn(agentAvatar).isAgent, isTrue);
        expect(
          avatarIn(
            find.byKey(const ValueKey('huddle-participant-avatar-self')),
          ).isAgent,
          isFalse,
        );
        // A person who is not on audio is not in the roster after admission.
        expect(
          find.byKey(const ValueKey('huddle-participant-avatar-person')),
          findsNothing,
        );

        await tester.tap(agentAvatar);
        await tester.pumpAndSettle();
        expect(
          avatarIn(
            find.byKey(
              const ValueKey('huddle-participant-spotlight-avatar-agent'),
            ),
          ).isAgent,
          isTrue,
        );
      },
    );

    testWidgets(
      'keeps a record-only Huddle agent after minimize and a failed record read',
      (tester) async {
        // Minimizing pops the call page. The agents read before that must
        // still apply when the call returns while records cannot be read.
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final transport = _HuddleTestTransport(
          peers: const {1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0)},
        );
        var recordReadFails = false;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'record-only-minimized-agent-call',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
            huddleMembers: [
              ChannelMember(
                pubkey: 'agent',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
            ],
            readHuddleRecordAgentPubkeys: () {
              if (recordReadFails) throw StateError('records not read');
              return const {'agent'};
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        final agentAvatar = find.byKey(
          const ValueKey('huddle-participant-avatar-agent'),
        );
        expect(agentAvatar, findsOneWidget);

        await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
        await tester.pumpAndSettle();
        recordReadFails = true;
        ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        ).invalidate(huddleManagedAgentRecordPubkeysProvider(_huddleChannelId));
        await tester.pumpAndSettle();

        await tester.tap(find.byKey(const ValueKey('huddle-drawer-expand')));
        await tester.pumpAndSettle();
        expect(agentAvatar, findsOneWidget);
        expect(
          tester
              .widget<AvatarImage>(
                find.descendant(
                  of: agentAvatar,
                  matching: find.byType(AvatarImage),
                ),
              )
              .isAgent,
          isTrue,
        );
      },
    );

    testWidgets(
      'shows preparing indicator for a Huddle agent known only by its record',
      (tester) async {
        // After relay PR #8494 an agent without NIP-OA joins with role
        // `member`. A managed-agent record from a trusted author still makes
        // it an agent in the Huddle.
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final typing = _FakeTypingNotifier([
          TypingEntry(
            pubkey: 'agent',
            expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
          ),
        ], channelId: _huddleChannelId);
        final transport = _HuddleTestTransport(
          peers: const {
            1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
            2: HuddlePeer(pubkey: 'agent', peerIndex: 2, epoch: 0),
          },
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'record-only-working-agent-call',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
            huddleMembers: [
              ChannelMember(
                pubkey: 'agent',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
            ],
            huddleRecordAgentPubkeys: const {'agent'},
            huddleTypingNotifier: typing,
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 500));
        await tester.pump(const Duration(milliseconds: 200));

        expect(
          find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
          findsOneWidget,
        );
        expect(
          find.bySemanticsLabel('Pollen, preparing a response'),
          findsOneWidget,
        );
      },
    );

    testWidgets('does not revive response dots when typing follows audio', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final typing = _FakeTypingNotifier(const [], channelId: _huddleChannelId);
      final transport = _HuddleTestTransport(
        peers: const {
          1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
          2: HuddlePeer(pubkey: 'agent', peerIndex: 2, epoch: 0),
        },
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'audio-before-working-signal',
              kind: EventKind.huddleStarted,
              pubkey: 'self',
              createdAt: now,
            ),
          ],
          users: const {
            'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
            'self': UserProfile(pubkey: 'self', displayName: 'Self'),
          },
          huddleTypingNotifier: typing,
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => transport,
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();

      transport.emitRemoteAudio(peerIndex: 2);
      await tester.pump();
      expect(find.bySemanticsLabel('Pollen, speaking'), findsOneWidget);

      // Let the active-speaker window close before the independently
      // transported typing signal arrives.
      await tester.pump(const Duration(milliseconds: 650));
      typing.setEntries([
        TypingEntry(
          pubkey: 'agent',
          expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
        ),
      ]);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('huddle-avatar-image-agent')),
        findsOneWidget,
      );
    });

    testWidgets('revives response dots for a new turn after audio completes', (
      tester,
    ) async {
      // Regression: a completed working cycle followed by a genuinely new one
      // must show the preparing indicator again. A single audio-seen latch
      // conflates late same-turn typing (suppress) with a fresh turn (show).
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final typing = _FakeTypingNotifier(const [], channelId: _huddleChannelId);
      final transport = _HuddleTestTransport(
        peers: const {
          1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
          2: HuddlePeer(pubkey: 'agent', peerIndex: 2, epoch: 0),
        },
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'new-turn-after-audio',
              kind: EventKind.huddleStarted,
              pubkey: 'self',
              createdAt: now,
            ),
          ],
          users: const {
            'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
            'self': UserProfile(pubkey: 'self', displayName: 'Self'),
          },
          huddleMembers: [
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2025),
            ),
          ],
          huddleTypingNotifier: typing,
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          huddleCurrentPubkey: 'self',
          huddleMediaFactory: _HuddleTestMedia.new,
          huddleTransportFactory: (_) => transport,
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();

      // Turn 1: audio speaks, then late same-turn typing must stay suppressed.
      transport.emitRemoteAudio(peerIndex: 2);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 650));
      typing.setEntries([
        TypingEntry(
          pubkey: 'agent',
          expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
        ),
      ]);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));
      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsNothing,
      );

      // Turn 1's working signal completes.
      typing.setEntries(const []);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      // Turn 2: a fresh working signal within the 1.2 s cooldown must show the
      // preparing indicator and announce it live again.
      typing.setEntries([
        TypingEntry(
          pubkey: 'agent',
          expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
        ),
      ]);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(
        find.byKey(const ValueKey('huddle-agent-preparing-response-agent')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('huddle-avatar-image-agent')),
        findsNothing,
      );
      expect(
        find.bySemanticsLabel('Pollen, preparing a response'),
        findsOneWidget,
      );
      expect(
        tester
            .getSemantics(
              find.byKey(const ValueKey('huddle-participant-avatar-agent')),
            )
            .flagsCollection
            .isLiveRegion,
        isTrue,
      );
    });

    testWidgets(
      'does not restart the profile subscription on speaker-level updates',
      (tester) async {
        // Regression: the logical-participant provider must select only
        // roster-relevant session fields. Watching the whole session would
        // recompute at the 50 ms speaker-level flush cadence, tearing down and
        // recreating the kind-0 profile subscription ~20x/sec while anyone is
        // speaking.
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final relaySession = _ProfileSubscriptionRelaySession();
        final transport = _HuddleTestTransport(
          peers: const {
            1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
            2: HuddlePeer(pubkey: 'agent', peerIndex: 2, epoch: 0),
          },
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'speaker-level-profile-churn',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
            relaySessionNotifier: relaySession,
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final baseline = relaySession.profileSubscriptions;
        expect(baseline, greaterThan(0));

        // Drive continuous speaker-level flushes: each frame within the 600 ms
        // active window refreshes the level and schedules a 50 ms flush that
        // republishes the whole session state.
        for (var i = 0; i < 10; i++) {
          transport.emitRemoteAudio(peerIndex: 2, sequence: i + 1);
          await tester.pump(const Duration(milliseconds: 50));
        }
        await tester.pumpAndSettle();

        expect(relaySession.profileSubscriptions, baseline);
      },
    );

    for (final window in [const Size(950, 670), const Size(466, 678)]) {
      testWidgets(
        'iOS Huddle keeps Tabler icons in native glass and respects reduced motion at $window',
        (tester) async {
          debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
          addTearDown(() => debugDefaultTargetPlatformOverride = null);
          final strip = ValueNotifier<FoldStrip?>(null);
          addTearDown(strip.dispose);
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = window;
          addTearDown(tester.view.reset);
          final media = _HuddleTestMedia();
          final transport = _HuddleTestTransport(
            peers: const {
              1: HuddlePeer(pubkey: 'desktop', peerIndex: 1, epoch: 0),
              2: HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0),
            },
          );
          await tester.pumpWidget(
            _buildTestable(
              messages: [
                _huddleMsg(
                  id: 'glass-call',
                  kind: EventKind.huddleStarted,
                  pubkey: 'self',
                  createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
                ),
              ],
              disableAnimations: true,
              huddleStrip: strip,
              relayConfigNotifier: _HuddleRelayConfigNotifier(),
              huddleCurrentPubkey: 'self',
              huddleHumanCountLoader: (_) async => 2,
              huddleMediaFactory: () => media,
              huddleTransportFactory: (_) => transport,
            ),
          );
          await tester.pumpAndSettle();
          await tester.tap(find.widgetWithText(FilledButton, 'Join'));
          await tester.pumpAndSettle();
          final controls = <String, IconData>{
            'huddle-minimize': BuzzIcons.chevronDown,
            'huddle-leave': BuzzIcons.phoneOff,
            'huddle-speaker-toggle': BuzzIcons.volume2,
            'huddle-mute-toggle': BuzzIcons.mic,
          };
          IosGlassNavigationButton glass(String key) =>
              tester.widget<IosGlassNavigationButton>(
                find.descendant(
                  of: find.byKey(ValueKey(key)),
                  matching: find.byType(IosGlassNavigationButton),
                ),
              );
          for (final entry in controls.entries) {
            final control = glass(entry.key);
            expect((control.artwork! as Icon).icon, entry.value);
            expect(control.label, '');
            expect(control.semanticLabel, isNotEmpty);
            expect(control.width, greaterThanOrEqualTo(48));
          }
          expect(
            find.byKey(const ValueKey('huddle-emoji-reactions')),
            findsNothing,
          );
          expect(find.bySemanticsLabel('Emoji reactions'), findsNothing);
          // UIKit announces isSelected as the selected trait, so the label
          // names the microphone state rather than the mute action.
          expect(glass('huddle-mute-toggle').isSelected, isTrue);
          expect(glass('huddle-mute-toggle').semanticLabel, 'Microphone on');
          glass('huddle-mute-toggle').onPressed!();
          await tester.pumpAndSettle();
          expect(glass('huddle-mute-toggle').isSelected, isFalse);
          expect(glass('huddle-mute-toggle').semanticLabel, 'Microphone off');
          expect(
            (glass('huddle-mute-toggle').artwork! as Icon).icon,
            BuzzIcons.micOff,
          );
          expect(glass('huddle-speaker-toggle').semanticLabel, 'Speaker off');
          glass('huddle-speaker-toggle').onPressed!();
          await tester.pumpAndSettle();
          expect(glass('huddle-speaker-toggle').isSelected, isTrue);
          expect(glass('huddle-speaker-toggle').semanticLabel, 'Speaker on');
          transport.emitRemoteAudio(levelDbov: -10);
          await tester.pump(const Duration(milliseconds: 50));
          await tester.pump();
          expect(
            tester
                .widget<Transform>(
                  find.byKey(
                    const ValueKey('huddle-speaking-avatar-scale-desktop'),
                  ),
                )
                .transform
                .storage
                .first,
            1,
          );
          expect(
            tester
                .widget<AnimatedOpacity>(
                  find.byKey(
                    const ValueKey('huddle-speaking-halo-opacity-desktop'),
                  ),
                )
                .opacity,
            0.5,
          );
          for (final side in [FoldStripSide.right, FoldStripSide.left]) {
            strip.value = FoldStrip(
              side: side,
              rect: Rect.fromLTWH(
                side == FoldStripSide.left ? 0 : window.width - 80,
                0,
                80,
                window.height,
              ),
              topClearance: 110,
              bottomClearance: 0,
              isClearanceEstimated: false,
            );
            await tester.pumpAndSettle();
            var previousBottom = 0.0;
            for (final key in [
              'huddle-leave',
              'huddle-minimize',
              'huddle-mute-toggle',
              'huddle-speaker-toggle',
            ]) {
              final rect = tester.getRect(find.byKey(ValueKey(key)));
              expect(
                rect.center.dx,
                side == FoldStripSide.left
                    ? lessThan(80)
                    : greaterThan(window.width - 80),
              );
              expect(rect.top, greaterThanOrEqualTo(previousBottom));
              previousBottom = rect.bottom;
            }
            Rect controlRect(String key) =>
                tester.getRect(find.byKey(ValueKey(key)));
            for (final pair in [
              ['huddle-leave', 'huddle-minimize'],
              ['huddle-mute-toggle', 'huddle-speaker-toggle'],
            ]) {
              expect(
                controlRect(pair[1]).top - controlRect(pair[0]).bottom,
                12,
              );
            }
            expect(
              tester
                  .getRect(
                    find.byKey(
                      const ValueKey('huddle-call-full-width-content'),
                    ),
                  )
                  .center
                  .dx,
              window.width / 2,
            );
            expect(
              tester
                  .getSize(
                    find.byKey(
                      const ValueKey('huddle-call-full-width-content'),
                    ),
                  )
                  .width,
              window.width,
            );
            expect(previousBottom, window.height - 24);
            expect(
              controlRect('huddle-leave').top,
              110 + (window.shortestSide < 600 ? 24 : 0),
            );
            expect(tester.takeException(), isNull);
          }
          strip.value = null;
          await tester.pumpAndSettle();
          expect(find.byKey(const ValueKey('huddle-call-rail')), findsNothing);
          expect(
            tester
                .getCenter(find.byKey(const ValueKey('huddle-mute-toggle')))
                .dx,
            greaterThan(
              tester
                  .getCenter(
                    find.byKey(const ValueKey('huddle-speaker-toggle')),
                  )
                  .dx,
            ),
          );
          for (final key in ['huddle-speaker-toggle', 'huddle-mute-toggle']) {
            expect(
              tester.getSize(find.byKey(ValueKey(key))),
              const Size(80, 80),
            );
          }
          expect(
            tester.getSize(find.byKey(const ValueKey('huddle-leave'))),
            const Size(64, 64),
          );
          expect(
            tester.getCenter(find.byKey(const ValueKey('huddle-minimize'))).dx,
            lessThan(
              tester.getCenter(find.byKey(const ValueKey('huddle-leave'))).dx,
            ),
          );
          glass('huddle-minimize').onPressed!();
          await tester.pumpAndSettle();
          expect(
            find.byKey(const ValueKey('huddle-call-controls')),
            findsNothing,
          );
          final drawer = find.byKey(const ValueKey('mobile-huddle-drawer'));
          expect(
            find.descendant(
              of: drawer,
              matching: find.byType(IosGlassNavigationButton),
            ),
            findsNothing,
          );
          expect(
            find.descendant(of: drawer, matching: find.byType(IconButton)),
            findsNWidgets(4),
          );
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();
          debugDefaultTargetPlatformOverride = null;
        },
      );
    }

    testWidgets(
      'opens the sparse full-screen call with avatar and audio controls',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final media = _HuddleTestMedia();
        final transport = _HuddleTestTransport(
          peers: const {
            1: HuddlePeer(pubkey: 'desktop', peerIndex: 1, epoch: 0),
            2: HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0),
            3: HuddlePeer(pubkey: 'agent', peerIndex: 3, epoch: 0),
          },
        );
        final users = _FakeUserCacheNotifier(const {
          'desktop': UserProfile(pubkey: 'desktop', displayName: 'Miles'),
          'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
          'self': UserProfile(pubkey: 'self', displayName: 'Self'),
        });
        final navigator = _RecordingNavigatorObserver();
        String? leftChannelId;
        final hapticCalls = <MethodCall>[];
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          SystemChannels.platform,
          (call) async {
            if (call.method == 'HapticFeedback.vibrate') {
              hapticCalls.add(call);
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

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'active-call-layout',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            userCacheNotifier: users,
            huddleMembers: [
              ChannelMember(
                pubkey: 'agent',
                role: 'bot',
                joinedAt: DateTime(2025),
              ),
            ],
            navigatorObservers: [navigator],
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) async => 2,
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => transport,
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (channelId) async => leftChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        expect(navigator.pushedRoutes.last, isA<PageRouteBuilder<void>>());
        final route = navigator.pushedRoutes.last as PageRouteBuilder<void>;
        expect(route.transitionDuration, const Duration(milliseconds: 280));
        expect(find.byKey(const ValueKey('huddle-minimize')), findsOneWidget);
        expect(find.byKey(const ValueKey('huddle-leave')), findsOneWidget);
        expect(
          tester.getSize(find.byKey(const ValueKey('huddle-leave'))),
          const Size.square(64),
        );
        expect(
          tester.getSize(find.byKey(const ValueKey('huddle-speaker-toggle'))),
          const Size.square(80),
        );
        expect(
          tester.getSize(find.byKey(const ValueKey('huddle-mute-toggle'))),
          const Size.square(80),
        );
        expect(
          find.byKey(const ValueKey('huddle-emoji-reactions')),
          findsNothing,
        );
        expect(
          (tester
                      .widget<Padding>(
                        find.byKey(const ValueKey('huddle-call-controls')),
                      )
                      .padding
                  as EdgeInsets)
              .bottom,
          0,
        );
        final speakerCenter = tester.getCenter(
          find.byKey(const ValueKey('huddle-speaker-toggle')),
        );
        final muteCenter = tester.getCenter(
          find.byKey(const ValueKey('huddle-mute-toggle')),
        );
        expect(speakerCenter.dy, closeTo(muteCenter.dy, 0.01));
        expect(
          (speakerCenter.dx + muteCenter.dx) / 2,
          closeTo(
            tester
                .getCenter(find.byKey(const ValueKey('huddle-call-controls')))
                .dx,
            0.01,
          ),
        );
        expect(find.text('Miles'), findsNothing);
        expect(find.text('Pollen'), findsNothing);
        expect(find.text('You'), findsNothing);
        expect(
          find.byWidgetPredicate(
            (widget) => widget is Semantics && widget.properties.label == 'You',
          ),
          findsOneWidget,
        );
        expect(
          tester
              .widget<Align>(
                find.byKey(const ValueKey('huddle-remote-participant-group')),
              )
              .alignment,
          const Alignment(0, 0.35),
        );
        expect(
          tester
              .widget<Align>(
                find.byKey(const ValueKey('huddle-local-participant')),
              )
              .alignment,
          const Alignment(0, -0.35),
        );
        expect(
          tester
              .getCenter(
                find.byKey(const ValueKey('huddle-speaking-ring-desktop')),
              )
              .dy,
          lessThan(
            tester
                .getCenter(
                  find.byKey(const ValueKey('huddle-speaking-ring-self')),
                )
                .dy,
          ),
        );
        expect(
          tester.getSize(find.byType(CircleAvatar).first),
          const Size.square(104),
        );
        expect(find.byIcon(BuzzIcons.userRound), findsNWidgets(3));
        await tester.tap(
          find.byKey(const ValueKey('huddle-participant-avatar-desktop')),
        );
        await tester.pump();
        expect(hapticCalls, hasLength(1));
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(
          find.byKey(const ValueKey('huddle-participant-modal-backdrop')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('huddle-participant-spotlight')),
          findsOneWidget,
        );
        await tester.pumpAndSettle();
        expect(find.text('Miles'), findsOneWidget);
        expect(
          find.byWidgetPredicate(
            (widget) =>
                widget is Semantics && widget.properties.label == 'Miles',
          ),
          findsNWidgets(2),
        );
        transport.emitRemoteAudio();
        await tester.pump();
        expect(
          find.byWidgetPredicate(
            (widget) =>
                widget is Semantics &&
                widget.properties.label == 'Miles, speaking',
          ),
          findsNWidgets(2),
        );
        users.replace(
          const UserProfile(pubkey: 'desktop', displayName: 'Miles Davis'),
        );
        await tester.pump();
        expect(find.text('Miles'), findsNothing);
        expect(find.text('Miles Davis'), findsOneWidget);
        expect(
          find.byWidgetPredicate(
            (widget) =>
                widget is Semantics &&
                widget.properties.label == 'Miles Davis, speaking',
          ),
          findsNWidgets(2),
        );
        users.replace(
          const UserProfile(pubkey: 'desktop', displayName: 'Miles'),
        );
        await tester.pump();
        expect(find.text('Pollen'), findsNothing);
        expect(find.byKey(const ValueKey('huddle-leave')), findsOneWidget);
        expect(
          find.byKey(const ValueKey('huddle-participant-label-desktop')),
          findsNothing,
        );

        transport.emitPeerLeave(1);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('huddle-participant-spotlight')),
          findsNothing,
        );
        transport.emitPeerJoin(
          const HuddlePeer(pubkey: 'desktop', peerIndex: 1, epoch: 1),
        );
        await tester.pump();

        await tester.tap(
          find.byKey(const ValueKey('huddle-participant-avatar-agent')),
        );
        await tester.pumpAndSettle();
        expect(hapticCalls, hasLength(2));
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(find.text('Pollen'), findsOneWidget);
        await tester.tapAt(const Offset(8, 8));
        await tester.pumpAndSettle();
        expect(find.text('Pollen'), findsNothing);

        await tester.tap(
          find.byKey(const ValueKey('huddle-participant-avatar-self')),
        );
        await tester.pumpAndSettle();
        expect(find.text('You'), findsNothing);
        expect(
          find.byKey(
            const ValueKey('huddle-participant-spotlight-avatar-self'),
          ),
          findsNothing,
        );
        expect(hapticCalls, hasLength(2));
        final selfSemantics = tester.widget<Semantics>(
          find.byWidgetPredicate(
            (widget) => widget is Semantics && widget.properties.label == 'You',
          ),
        );
        expect(selfSemantics.properties.button, isFalse);
        expect(selfSemantics.properties.onTap, isNull);
        expect(selfSemantics.properties.hint, isNull);
        hapticCalls.clear();
        expect(find.text('Connected'), findsNothing);
        expect(find.text('Waiting for remote audio'), findsNothing);
        expect(find.text('Microphone muted'), findsNothing);

        expect(find.byKey(const ValueKey('huddle-more')), findsNothing);
        expect(find.byKey(const ValueKey('huddle-end')), findsNothing);
        expect(find.text('End for everyone'), findsNothing);

        transport.emitRemoteAudio();
        await tester.pump();
        expect(
          find.bySemanticsLabel(RegExp(r'Miles, speaking')),
          findsOneWidget,
        );
        final ringSize = tester.getSize(
          find.byKey(const ValueKey('huddle-speaking-halo-desktop')),
        );
        final portraitSize = tester.getSize(
          find.byKey(const ValueKey('huddle-avatar-image-desktop')),
        );
        expect(ringSize.width, greaterThan(portraitSize.width));
        expect(ringSize.width, lessThan(portraitSize.width * 1.2));
        final ringClip = tester.widget<ClipPath>(
          find
              .ancestor(
                of: find.byKey(const ValueKey('huddle-speaking-halo-desktop')),
                matching: find.byType(ClipPath),
              )
              .first,
        );
        final ringPath = ringClip.clipper!.getClip(ringSize);
        expect(ringPath.contains(ringSize.center(Offset.zero)), isFalse);
        expect(ringPath.contains(Offset(ringSize.width / 2, 2)), isTrue);
        await tester.pump(const Duration(milliseconds: 70));
        final mediumScaleMidTransition = tester
            .widget<Transform>(
              find.byKey(
                const ValueKey('huddle-speaking-avatar-scale-desktop'),
              ),
            )
            .transform
            .storage
            .first;
        expect(mediumScaleMidTransition, greaterThan(1));
        expect(mediumScaleMidTransition, lessThan(1.0273));
        await tester.pump(const Duration(milliseconds: 70));
        final mediumSpeakingScale = tester
            .widget<Transform>(
              find.byKey(
                const ValueKey('huddle-speaking-avatar-scale-desktop'),
              ),
            )
            .transform
            .storage
            .first;
        expect(mediumSpeakingScale, closeTo(1.0273, 0.01));

        transport.emitRemoteAudio(levelDbov: -10, sequence: 2);
        await tester.pump(const Duration(milliseconds: 50));
        await tester.pump(const Duration(milliseconds: 70));
        final loudScaleMidTransition = tester
            .widget<Transform>(
              find.byKey(
                const ValueKey('huddle-speaking-avatar-scale-desktop'),
              ),
            )
            .transform
            .storage
            .first;
        expect(loudScaleMidTransition, greaterThan(mediumSpeakingScale));
        expect(loudScaleMidTransition, lessThan(1.036));
        await tester.pump(const Duration(milliseconds: 70));
        final loudSpeakingScale = tester
            .widget<Transform>(
              find.byKey(
                const ValueKey('huddle-speaking-avatar-scale-desktop'),
              ),
            )
            .transform
            .storage
            .first;
        expect(loudSpeakingScale, closeTo(1.036, 0.01));
        expect(loudSpeakingScale, greaterThan(mediumSpeakingScale));
        expect(loudSpeakingScale, lessThanOrEqualTo(1.036));

        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-speaker-toggle')),
            matching: find.byIcon(BuzzIcons.volume2),
          ),
          findsOneWidget,
        );
        final speakerIcon = find.descendant(
          of: find.byKey(const ValueKey('huddle-speaker-toggle')),
          matching: find.byIcon(BuzzIcons.volume2),
        );
        final leaveIcon = find.descendant(
          of: find.byKey(const ValueKey('huddle-leave')),
          matching: find.byIcon(BuzzIcons.phoneOff),
        );
        expect(tester.widget<Icon>(speakerIcon).size, 28);
        expect(tester.widget<Icon>(leaveIcon).size, 28);
        final inactiveSpeakerButton = tester.widget<IconButton>(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-speaker-toggle')),
            matching: find.byType(IconButton),
          ),
        );
        expect(
          tester
              .widget<Semantics>(
                find
                    .descendant(
                      of: find.byKey(const ValueKey('huddle-speaker-toggle')),
                      matching: find.byType(Semantics),
                    )
                    .first,
              )
              .properties
              .toggled,
          isFalse,
        );
        final inactiveSpeakerFill = inactiveSpeakerButton.style?.backgroundColor
            ?.resolve(const <WidgetState>{});
        await tester.tap(find.byKey(const ValueKey('huddle-speaker-toggle')));
        await tester.pump();
        expect(hapticCalls, hasLength(1));
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-speaker-toggle')),
            matching: find.byIcon(BuzzIcons.volume2),
          ),
          findsOneWidget,
        );
        final activeSpeakerButton = tester.widget<IconButton>(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-speaker-toggle')),
            matching: find.byType(IconButton),
          ),
        );
        expect(
          activeSpeakerButton.style?.backgroundColor?.resolve(
            const <WidgetState>{},
          ),
          isNot(inactiveSpeakerFill),
        );
        expect(
          tester
              .widget<Semantics>(
                find
                    .descendant(
                      of: find.byKey(const ValueKey('huddle-speaker-toggle')),
                      matching: find.byType(Semantics),
                    )
                    .first,
              )
              .properties
              .toggled,
          isTrue,
        );

        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-mute-toggle')),
            matching: find.byIcon(BuzzIcons.mic),
          ),
          findsOneWidget,
        );
        expect(
          tester
              .widget<Icon>(
                find.descendant(
                  of: find.byKey(const ValueKey('huddle-mute-toggle')),
                  matching: find.byIcon(BuzzIcons.mic),
                ),
              )
              .size,
          28,
        );
        await tester.tap(find.byKey(const ValueKey('huddle-mute-toggle')));
        await tester.pump();
        expect(hapticCalls, hasLength(2));
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-mute-toggle')),
            matching: find.byIcon(BuzzIcons.micOff),
          ),
          findsOneWidget,
        );
        expect(
          tester
              .widget<Semantics>(
                find
                    .descendant(
                      of: find.byKey(const ValueKey('huddle-mute-toggle')),
                      matching: find.byType(Semantics),
                    )
                    .first,
              )
              .properties
              .toggled,
          isTrue,
        );

        expect(
          find.byKey(const ValueKey('huddle-emoji-reactions')),
          findsNothing,
        );
        expect(find.bySemanticsLabel('Emoji reactions'), findsNothing);

        await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
        await tester.pumpAndSettle();
        expect(
          hapticCalls.where(
            (call) => call.arguments == 'HapticFeedbackType.selectionClick',
          ),
          hasLength(3),
        );
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(find.widgetWithText(FilledButton, 'Open'), findsOneWidget);
        expect(
          tester
              .widget<AnimatedPositioned>(
                find.byKey(
                  const ValueKey('mobile-huddle-app-surface-position'),
                ),
              )
              .bottom,
          80,
        );
        final appSurface = tester.widget<AnimatedContainer>(
          find.byKey(const ValueKey('mobile-huddle-app-surface')),
        );
        final appSurfaceDecoration = appSurface.decoration! as BoxDecoration;
        final appSurfaceRadius =
            appSurfaceDecoration.borderRadius! as BorderRadius;
        expect(appSurfaceRadius.bottomLeft.x, 24);
        expect(appSurfaceRadius.bottomRight.x, 24);
        expect(
          tester.getSize(find.byKey(const ValueKey('huddle-drawer-expand'))),
          const Size.square(64),
        );
        expect(
          tester.getSize(
            find.byKey(const ValueKey('huddle-drawer-speaker-toggle')),
          ),
          const Size.square(64),
        );
        expect(
          tester.getSize(
            find.byKey(const ValueKey('huddle-drawer-mute-toggle')),
          ),
          const Size.square(64),
        );
        expect(
          tester.getSize(find.byKey(const ValueKey('huddle-drawer-leave'))),
          const Size.square(64),
        );
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-drawer-expand')),
            matching: find.byIcon(BuzzIcons.chevronUp),
          ),
          findsOneWidget,
        );
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('huddle-drawer-mute-toggle')),
            matching: find.byIcon(BuzzIcons.micOff),
          ),
          findsOneWidget,
        );
        expect(find.bySemanticsLabel('Unmute'), findsOneWidget);

        await tester.tap(
          find.byKey(const ValueKey('huddle-drawer-speaker-toggle')),
        );
        await tester.pump();
        expect(
          hapticCalls.where(
            (call) => call.arguments == 'HapticFeedbackType.selectionClick',
          ),
          hasLength(4),
        );
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');

        await tester.tap(
          find.byKey(const ValueKey('huddle-drawer-mute-toggle')),
        );
        await tester.pump();
        expect(
          hapticCalls.where(
            (call) => call.arguments == 'HapticFeedbackType.selectionClick',
          ),
          hasLength(5),
        );
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(
          tester
              .widget<AnimatedPositioned>(
                find.byKey(
                  const ValueKey('mobile-huddle-app-surface-position'),
                ),
              )
              .bottom,
          80,
        );

        final drawerRect = tester.getRect(
          find.byKey(const ValueKey('mobile-huddle-drawer')),
        );
        final drawerOffset = tester.widget<Transform>(
          find.byKey(const ValueKey('huddle-drawer-control-offset')),
        );
        expect(drawerOffset.transform.storage[13], -8);
        final primaryControlsRect = tester.getRect(
          find.byKey(const ValueKey('huddle-drawer-primary-controls')),
        );
        final leaveRect = tester.getRect(
          find.byKey(const ValueKey('huddle-drawer-leave')),
        );
        expect(
          primaryControlsRect.left,
          closeTo(drawerRect.left + Grid.gutter, 0.01),
        );
        expect(leaveRect.right, closeTo(drawerRect.right - Grid.gutter, 0.01));
        final drawerControlCenter = drawerRect.center.dy;
        for (final key in const [
          ValueKey('huddle-drawer-expand'),
          ValueKey('huddle-drawer-speaker-toggle'),
          ValueKey('huddle-drawer-mute-toggle'),
          ValueKey('huddle-drawer-leave'),
        ]) {
          expect(
            tester.getCenter(find.byKey(key)).dy,
            closeTo(drawerControlCenter - 8, 0.01),
          );
        }
        await tester.tap(find.byKey(const ValueKey('huddle-drawer-expand')));
        await tester.pumpAndSettle();
        expect(
          hapticCalls.where(
            (call) => call.arguments == 'HapticFeedbackType.selectionClick',
          ),
          hasLength(6),
        );
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(find.byKey(const ValueKey('huddle-minimize')), findsOneWidget);
        expect(
          tester
              .widget<AnimatedPositioned>(
                find.byKey(
                  const ValueKey('mobile-huddle-app-surface-position'),
                ),
              )
              .bottom,
          0,
        );

        await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
        await tester.pumpAndSettle();
        expect(
          hapticCalls.where(
            (call) => call.arguments == 'HapticFeedbackType.selectionClick',
          ),
          hasLength(7),
        );
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        await tester.tap(find.byKey(const ValueKey('huddle-drawer-leave')));
        await tester.pump();
        expect(
          hapticCalls.where(
            (call) => call.arguments == 'HapticFeedbackType.selectionClick',
          ),
          hasLength(8),
        );
        expect(hapticCalls.last.arguments, 'HapticFeedbackType.selectionClick');
        expect(
          tester
              .widget<AnimatedPositioned>(
                find.byKey(
                  const ValueKey('mobile-huddle-app-surface-position'),
                ),
              )
              .bottom,
          0,
        );
        for (
          var attempt = 0;
          attempt < 100 && leftChannelId == null;
          attempt++
        ) {
          await tester.pump();
        }
        expect(media.state.phase, HuddleMediaPhase.stopped);
        expect(leftChannelId, _huddleChannelId);
      },
    );

    testWidgets(
      'caps a dense Huddle roster at ten avatars with an overflow count',
      (tester) async {
        const membershipAgentPubkey = 'membership-agent';
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        // The relay caps a room at 25 peers, so 24 remotes plus the local
        // participant exercises the densest supported call.
        final remotePubkeys = List.generate(24, (index) => 'guest-$index');
        final transport = _HuddleTestTransport(
          peers: {
            0: const HuddlePeer(pubkey: 'self', peerIndex: 0, epoch: 0),
            for (var index = 0; index < remotePubkeys.length; index++)
              index + 1: HuddlePeer(
                pubkey: remotePubkeys[index],
                peerIndex: index + 1,
                epoch: 0,
              ),
          },
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'dense-call-layout',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: {
              'self': const UserProfile(pubkey: 'self', displayName: 'Self'),
              membershipAgentPubkey: const UserProfile(
                pubkey: membershipAgentPubkey,
                displayName: 'Membership agent',
              ),
              for (final pubkey in remotePubkeys)
                pubkey: UserProfile(pubkey: pubkey, displayName: pubkey),
            },
            huddleMembers: [
              for (final pubkey in remotePubkeys)
                ChannelMember(
                  pubkey: pubkey,
                  role: 'member',
                  joinedAt: DateTime(2025),
                ),
              ChannelMember(
                pubkey: membershipAgentPubkey,
                role: 'bot',
                joinedAt: DateTime(2025),
              ),
            ],
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final remoteRegion = find.byKey(
          const ValueKey('huddle-remote-participant-region'),
        );
        expect(
          tester.widget<FractionallySizedBox>(remoteRegion).heightFactor,
          0.58,
        );
        expect(
          find.descendant(
            of: remoteRegion,
            matching: find.byType(SingleChildScrollView),
          ),
          findsNothing,
        );
        for (final pubkey in remotePubkeys.take(10)) {
          expect(
            find.byKey(ValueKey('huddle-participant-avatar-$pubkey')),
            findsOneWidget,
          );
        }
        for (final pubkey in remotePubkeys.skip(10)) {
          expect(
            find.byKey(ValueKey('huddle-participant-avatar-$pubkey')),
            findsNothing,
          );
        }
        expect(
          find.byKey(const ValueKey('huddle-participant-overflow')),
          findsOneWidget,
        );
        expect(find.text('+15'), findsOneWidget);

        await tester.tap(
          find.byKey(const ValueKey('huddle-participant-overflow')),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('huddle-participant-roster')),
          findsOneWidget,
        );
        expect(find.text('15 more people'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('huddle-participant-roster-row-guest-10')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('huddle-participant-roster-row-guest-0')),
          findsNothing,
        );
        await tester.scrollUntilVisible(
          find.byKey(const ValueKey('huddle-participant-roster-row-guest-23')),
          200,
          scrollable: find.descendant(
            of: find.byKey(const ValueKey('huddle-participant-roster-list')),
            matching: find.byType(Scrollable),
          ),
        );
        expect(
          find.byKey(const ValueKey('huddle-participant-roster-row-guest-23')),
          findsOneWidget,
        );
        final membershipAgentRow = find.byKey(
          const ValueKey(
            'huddle-participant-roster-row-$membershipAgentPubkey',
          ),
        );
        await tester.scrollUntilVisible(
          membershipAgentRow,
          200,
          scrollable: find.descendant(
            of: find.byKey(const ValueKey('huddle-participant-roster-list')),
            matching: find.byType(Scrollable),
          ),
        );
        expect(membershipAgentRow, findsOneWidget);
        // The `bot` role alone makes it an agent: no profile attestation or
        // directory label is needed for the agent avatar.
        AvatarImage rowAvatar(Finder row) => tester.widget<AvatarImage>(
          find.descendant(of: row, matching: find.byType(AvatarImage)),
        );
        expect(rowAvatar(membershipAgentRow).isAgent, isTrue);
        expect(
          rowAvatar(
            find.byKey(
              const ValueKey('huddle-participant-roster-row-guest-23'),
            ),
          ).isAgent,
          isFalse,
        );
        await tester.tapAt(const Offset(8, 8));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('huddle-participant-roster')),
          findsNothing,
        );

        final firstRemoteRing = find.byKey(
          const ValueKey('huddle-speaking-ring-guest-0'),
        );
        final firstRemoteAvatar = find
            .descendant(
              of: firstRemoteRing,
              matching: find.byType(CircleAvatar),
            )
            .first;
        expect(tester.getSize(firstRemoteAvatar).width, lessThan(104));
        expect(tester.takeException(), isNull);
      },
    );

    testWidgets(
      'bursts remote Huddle reactions and ignores the local relay echo',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final relaySession = _HuddleReactionRelaySession();

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'reaction-call',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop', displayName: 'Miles'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        for (
          var attempt = 0;
          attempt < 20 && relaySession.reactionFilter == null;
          attempt++
        ) {
          await tester.pump();
        }

        expect(
          relaySession.reactionFilter?.kinds,
          contains(EventKind.huddleReaction),
        );
        expect(relaySession.reactionFilter?.tags['#h'], [_huddleChannelId]);
        expect(relaySession.reactionFilter?.since, isNotNull);

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final burstController = container.read(emojiBurstControllerProvider);
        expect(burstController.hasParticles, isFalse);
        final remoteAvatarCenter = tester.getCenter(
          find.byKey(const ValueKey('huddle-speaking-ring-desktop')),
        );

        relaySession.emitReaction(pubkey: 'self', emoji: '🎉');
        await tester.pump();
        expect(burstController.hasParticles, isFalse);

        relaySession.emitReaction(pubkey: 'desktop', emoji: '🎉');
        await tester.pump();
        expect(burstController.hasParticles, isTrue);
        expect(burstController.debugLastBurstOrigin, remoteAvatarCenter);
      },
    );

    testWidgets(
      'centers a solo participant and moves them when another person joins',
      (tester) async {
        const guestPubkey = 'guest';
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final transport = _HuddleTestTransport(
          peers: const {2: HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0)},
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'solo-call-motion',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
              guestPubkey: UserProfile(
                pubkey: guestPubkey,
                displayName: 'Guest',
              ),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: _ReconnectingRelaySession(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final stage = find.byKey(const ValueKey('huddle-participant-stage'));
        final localAvatar = find.byKey(
          const ValueKey('huddle-speaking-ring-self'),
        );
        final soloCenter = tester.getCenter(localAvatar).dy;
        expect(soloCenter, closeTo(tester.getCenter(stage).dy, 1));

        transport.emitPeerJoin(
          const HuddlePeer(pubkey: guestPubkey, peerIndex: 1, epoch: 0),
        );
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 130));
        final movingCenter = tester.getCenter(localAvatar).dy;
        expect(movingCenter, greaterThan(soloCenter));

        await tester.pumpAndSettle();
        final occupiedCenter = tester.getCenter(localAvatar).dy;
        expect(occupiedCenter, greaterThan(movingCenter));
        expect(
          tester
              .getCenter(
                find.byKey(const ValueKey('huddle-speaking-ring-$guestPubkey')),
              )
              .dy,
          lessThan(occupiedCenter),
        );
      },
    );

    testWidgets(
      'shows admitted agents from membership before their audio peer joins',
      (tester) async {
        const addedMemberPubkey =
            'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final membersNotifier = _MutableHuddleMembersNotifier(const []);
        final transport = _HuddleTestTransport();

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'authoritative-live-roster',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop', displayName: 'Miles'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
              addedMemberPubkey: UserProfile(
                pubkey: addedMemberPubkey,
                displayName: 'Added member',
              ),
            },
            huddleMembersNotifier: membersNotifier,
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: _ReconnectingRelaySession(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final desktopAvatar = find.byKey(
          const ValueKey('huddle-speaking-ring-desktop'),
        );
        final initialDesktopCenter = tester.getCenter(desktopAvatar);

        membersNotifier.replace([
          ChannelMember(
            pubkey: addedMemberPubkey,
            role: 'bot',
            joinedAt: DateTime(2025),
          ),
        ]);
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 100));
        expect(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$addedMemberPubkey'),
          ),
          findsOneWidget,
        );

        final addedMemberScale = find.byKey(
          const ValueKey('huddle-participant-entry-scale-$addedMemberPubkey'),
        );
        expect(
          tester.widget<Transform>(addedMemberScale).transform.storage[0],
          closeTo(0.72, 0.01),
        );
        await tester.pump(const Duration(milliseconds: 120));
        final movingDesktopCenter = tester.getCenter(desktopAvatar);
        expect(
          tester.widget<Transform>(addedMemberScale).transform.storage[0],
          greaterThan(0.72),
        );
        expect(
          (movingDesktopCenter - initialDesktopCenter).distance,
          greaterThan(1),
        );
        expect(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$addedMemberPubkey'),
          ),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('huddle-participant-avatar-desktop')),
          findsOneWidget,
        );

        await tester.tap(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$addedMemberPubkey'),
          ),
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('huddle-participant-spotlight')),
          findsOneWidget,
        );
        expect(find.text('Added member'), findsOneWidget);
        await tester.tapAt(const Offset(8, 8));
        await tester.pumpAndSettle();

        await tester.pumpAndSettle();
        final settledDesktopCenter = tester.getCenter(desktopAvatar);
        expect(
          (settledDesktopCenter - movingDesktopCenter).distance,
          greaterThan(1),
        );
        expect(
          (settledDesktopCenter - initialDesktopCenter).distance,
          greaterThan(1),
        );
        expect(
          tester.widget<Transform>(addedMemberScale).transform.storage[0],
          closeTo(1, 0.01),
        );

        // The avatar reflects logical membership, so an audio connection ending
        // does not remove the agent. Removing its membership does.
        transport.emitPeerJoin(
          const HuddlePeer(pubkey: addedMemberPubkey, peerIndex: 3, epoch: 0),
        );
        await tester.pump();
        transport.emitPeerLeave(3);
        await tester.pump();
        expect(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$addedMemberPubkey'),
          ),
          findsOneWidget,
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$addedMemberPubkey'),
          ),
          findsOneWidget,
        );

        membersNotifier.replace(const []);
        await tester.pumpAndSettle();
        expect(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$addedMemberPubkey'),
          ),
          findsNothing,
        );
      },
    );

    testWidgets(
      'does not show admitted human membership without an audio peer',
      (tester) async {
        const invitedHumanPubkey =
            'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final membersNotifier = _MutableHuddleMembersNotifier(const []);

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'human-membership-is-not-audio-presence',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop', displayName: 'Desktop'),
              'self': UserProfile(pubkey: 'self', displayName: 'Self'),
              invitedHumanPubkey: UserProfile(
                pubkey: invitedHumanPubkey,
                displayName: 'Invited human',
              ),
            },
            huddleMembersNotifier: membersNotifier,
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        membersNotifier.replace([
          ChannelMember(
            pubkey: invitedHumanPubkey,
            role: 'member',
            joinedAt: DateTime(2025),
          ),
        ]);
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 100));

        expect(
          find.byKey(
            const ValueKey('huddle-participant-avatar-$invitedHumanPubkey'),
          ),
          findsNothing,
        );
      },
    );

    testWidgets('top-right call end leaves audio and the backing channel', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final media = _HuddleTestMedia();
      final transport = _HuddleTestTransport();
      String? leftChannelId;
      final hapticCalls = <MethodCall>[];
      tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        (call) async {
          if (call.method == 'HapticFeedback.vibrate') {
            hapticCalls.add(call);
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

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'active-call-leave',
              kind: EventKind.huddleStarted,
              pubkey: 'desktop',
              createdAt: now,
            ),
          ],
          users: const {
            'desktop': UserProfile(pubkey: 'desktop'),
            'self': UserProfile(pubkey: 'self'),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          relaySessionNotifier: _ReconnectingRelaySession(),
          huddleCurrentPubkey: 'self',
          huddleHumanCountLoader: (_) async => 2,
          huddleMediaFactory: () => media,
          huddleTransportFactory: (_) => transport,
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onLeaveChannel: (channelId) async => leftChannelId = channelId,
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();
      final hangup = find.byKey(const ValueKey('huddle-leave'));
      expect(
        tester.getCenter(hangup).dy,
        lessThan(
          tester.getCenter(find.byKey(const ValueKey('huddle-mute-toggle'))).dy,
        ),
      );

      await tester.tap(hangup);
      await tester.pump();
      expect(hapticCalls, hasLength(1));
      expect(hapticCalls.single.arguments, 'HapticFeedbackType.selectionClick');
      for (var attempt = 0; attempt < 100 && leftChannelId == null; attempt++) {
        await tester.pump();
      }
      for (var attempt = 0; attempt < 20; attempt++) {
        await tester.pump();
      }
      await tester.pump(const Duration(milliseconds: 300));
      await tester.pump(const Duration(milliseconds: 300));
      await tester.pump();

      expect(leftChannelId, '8d764100-fd8f-44cf-9c98-6d8fbd739b8c');
    });

    testWidgets(
      'leaving one owner device preserves the other owner admission',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final media = _HuddleTestMedia();
        final transport = _HuddleTestTransport(
          peers: const {
            1: HuddlePeer(pubkey: 'self', peerIndex: 1, epoch: 0),
            2: HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0),
          },
        );
        final relaySession = _ReconnectingRelaySession();
        String? leftChannelId;
        String? archivedChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'last-human-call-leave',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleMembers: [
              ChannelMember(
                pubkey: 'self',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
              ChannelMember(
                pubkey: 'agent',
                role: 'bot',
                joinedAt: DateTime(2025),
              ),
            ],
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => transport,
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (channelId) async => leftChannelId = channelId,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        relaySession.connect();
        await tester.pump();
        await tester.tap(find.byKey(const ValueKey('huddle-leave')));
        await tester.pump();
        for (
          var attempt = 0;
          attempt < 100 && archivedChannelId == null;
          attempt++
        ) {
          await tester.pump();
        }
        for (var attempt = 0; attempt < 20; attempt++) {
          await tester.pump();
        }
        await tester.pump(const Duration(milliseconds: 300));
        await tester.pump(const Duration(milliseconds: 300));
        await tester.pump();

        expect(leftChannelId, isNull);
        expect(archivedChannelId, isNull);
        expect(
          relaySession.publishedKinds,
          isNot(contains(EventKind.huddleEnded)),
        );
      },
    );

    for (final scenario in [
      (anotherDevice: false, otherHuman: false),
      (anotherDevice: true, otherHuman: false),
      (anotherDevice: false, otherHuman: true),
    ]) {
      final anotherDevice = scenario.anotherDevice;
      final shouldEnd = !anotherDevice && !scenario.otherHuman;
      testWidgets(
        'Codex DM hangup ends only after the last human device: $scenario',
        (tester) async {
          final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
          final media = _HuddleTestMedia();
          final transport = _HuddleTestTransport(
            peers: {
              2: const HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0),
              if (anotherDevice)
                3: const HuddlePeer(pubkey: 'self', peerIndex: 3, epoch: 0),
            },
          );
          final relaySession = _ReconnectingRelaySession();
          String? leftChannelId;
          String? archivedChannelId;

          await tester.pumpWidget(
            _buildTestable(
              channel: Channel(
                id: _channelId,
                name: 'Codex',
                description: '',
                channelType: 'dm',
                visibility: 'private',
                createdBy: 'self',
                createdAt: DateTime(2025),
                memberCount: 2,
                participants: const ['Self', 'Agent'],
                participantPubkeys: const ['self', 'agent'],
                isMember: true,
              ),
              voiceAgents: scenario.otherHuman ? const {} : const {'agent'},
              huddleHumanCountLoader: (_) async => scenario.otherHuman ? 2 : 1,
              messages: [
                _huddleMsg(
                  id: 'last-human-call-leave',
                  kind: EventKind.huddleStarted,
                  pubkey: 'desktop',
                  createdAt: now,
                ),
              ],
              users: const {
                'desktop': UserProfile(pubkey: 'desktop'),
                'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
                'self': UserProfile(pubkey: 'self'),
              },
              relayConfigNotifier: _HuddleRelayConfigNotifier(),
              relaySessionNotifier: relaySession,
              huddleCurrentPubkey: 'self',
              huddleMembers: [
                ChannelMember(
                  pubkey: 'self',
                  role: 'member',
                  joinedAt: DateTime(2025),
                ),
                ChannelMember(
                  pubkey: 'agent',
                  role: scenario.otherHuman ? 'member' : 'bot',
                  joinedAt: DateTime(2025),
                ),
              ],
              huddleMediaFactory: () => media,
              huddleTransportFactory: (_) => transport,
              createChannelActions: (ref) => _FakeChannelActions(
                ref,
                onLeaveChannel: (channelId) async => leftChannelId = channelId,
                onArchiveChannel: (channelId) async =>
                    archivedChannelId = channelId,
              ),
            ),
          );
          await tester.pumpAndSettle();

          await tester.tap(find.widgetWithText(FilledButton, 'Join'));
          await tester.pumpAndSettle();
          relaySession.connect();
          await tester.pump();
          await tester.tap(find.byKey(const ValueKey('huddle-leave')));
          await tester.pump();
          for (
            var attempt = 0;
            attempt < 100 && archivedChannelId == null;
            attempt++
          ) {
            await tester.pump();
          }
          for (var attempt = 0; attempt < 20; attempt++) {
            await tester.pump();
          }
          await tester.pump(const Duration(milliseconds: 300));
          await tester.pump(const Duration(milliseconds: 300));
          await tester.pump();

          expect(leftChannelId, isNull);
          expect(
            archivedChannelId,
            shouldEnd ? '8d764100-fd8f-44cf-9c98-6d8fbd739b8c' : isNull,
          );
          expect(
            relaySession.publishedKinds,
            shouldEnd
                ? contains(EventKind.huddleEnded)
                : isNot(contains(EventKind.huddleEnded)),
          );
        },
      );
    }

    testWidgets('top-right call end auto-ends for the last human', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final media = _HuddleTestMedia();
      final transport = _HuddleTestTransport();
      final relaySession = _ReconnectingRelaySession();
      String? leftChannelId;
      String? archivedChannelId;

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'last-human-call-leave',
              kind: EventKind.huddleStarted,
              pubkey: 'desktop',
              createdAt: now,
            ),
          ],
          users: const {
            'desktop': UserProfile(pubkey: 'desktop'),
            'agent': UserProfile(pubkey: 'agent', displayName: 'Pollen'),
            'self': UserProfile(pubkey: 'self'),
          },
          relayConfigNotifier: _HuddleRelayConfigNotifier(),
          relaySessionNotifier: relaySession,
          huddleCurrentPubkey: 'self',
          huddleMembers: [
            ChannelMember(
              pubkey: 'self',
              role: 'member',
              joinedAt: DateTime(2025),
            ),
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2025),
            ),
          ],
          huddleMediaFactory: () => media,
          huddleTransportFactory: (_) => transport,
          createChannelActions: (ref) => _FakeChannelActions(
            ref,
            onLeaveChannel: (channelId) async => leftChannelId = channelId,
            onArchiveChannel: (channelId) async =>
                archivedChannelId = channelId,
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pumpAndSettle();
      relaySession.connect();
      await tester.pump();
      await tester.tap(find.byKey(const ValueKey('huddle-leave')));
      await tester.pump();
      for (
        var attempt = 0;
        attempt < 100 && archivedChannelId == null;
        attempt++
      ) {
        await tester.pump();
      }
      for (var attempt = 0; attempt < 20; attempt++) {
        await tester.pump();
      }
      await tester.pump(const Duration(milliseconds: 300));
      await tester.pump(const Duration(milliseconds: 300));
      await tester.pump();

      expect(leftChannelId, isNull);
      expect(archivedChannelId, '8d764100-fd8f-44cf-9c98-6d8fbd739b8c');
      expect(relaySession.publishedKinds, contains(EventKind.huddleEnded));
    });

    testWidgets(
      'duplicate hangup still completes the admitted lifecycle after local teardown',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final media = _HuddleTestMedia();
        final transport = _HuddleTestTransport();
        final humanCount = Completer<int>();
        final relaySession = _ReconnectingRelaySession();
        String? archivedChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'pending-member-lookup-leave',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {'self': UserProfile(pubkey: 'self')},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) => humanCount.future,
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => transport,
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const ValueKey('huddle-leave')));
        final huddleContainer = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        unawaited(
          huddleContainer.read(mobileHuddleControllerProvider.notifier).leave(),
        );
        for (var attempt = 0; attempt < 20; attempt++) {
          await tester.pump();
        }
        await tester.pump(const Duration(milliseconds: 300));

        expect(find.byKey(const ValueKey('huddle-leave')), findsNothing);
        expect(media.state.phase, HuddleMediaPhase.stopped);
        expect(archivedChannelId, isNull);

        humanCount.complete(1);
        for (
          var attempt = 0;
          attempt < 100 && archivedChannelId == null;
          attempt++
        ) {
          await tester.pump();
        }

        expect(archivedChannelId, _huddleChannelId);
        expect(relaySession.publishedKinds, contains(EventKind.huddleEnded));
      },
    );

    testWidgets(
      'rejected non-creator end preserves the later leave lifecycle',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        String? leftChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'non-creator-end',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: _ReconnectingRelaySession(),
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) async => 2,
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (channelId) async => leftChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final controller = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        ).read(mobileHuddleControllerProvider.notifier);
        await expectLater(controller.end(), throwsStateError);
        await controller.leave();

        expect(leftChannelId, _huddleChannelId);
      },
    );

    testWidgets(
      'community transition cancels and awaits an in-flight Huddle start',
      (tester) async {
        final createGate = Completer<void>();
        final relaySession = _ReconnectingRelaySession(
          huddleCreatePublishGate: createGate.future,
        );
        String? archivedChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            users: const {'self': UserProfile(pubkey: 'self')},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(
          find.byKey(const ValueKey('channel-header-settings-trigger')),
        );
        await tester.pumpAndSettle();
        await _scrollDetailsTo(tester, find.text('Start a huddle'));
        // A stray tap asks first; Cancel leaves no Huddle behind.
        final readsBeforeTap = relaySession.lifecycleReads;
        await tester.tap(find.text('Start a huddle'));
        await tester.pumpAndSettle();
        expect(find.text('Start a Huddle?'), findsOneWidget);
        expect(relaySession.lifecycleReads, readsBeforeTap);
        await tester.tap(find.widgetWithText(TextButton, 'Cancel'));
        await tester.pumpAndSettle();
        expect(find.text('Start a Huddle?'), findsNothing);
        expect(relaySession.huddleCreatePublishStarted.isCompleted, isFalse);

        await tester.tap(find.text('Start a huddle'));
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Start Huddle'));
        await tester.pump();
        await relaySession.huddleCreatePublishStarted.future;
        var transitionCompleted = false;
        final transition =
            ProviderScope.containerOf(
              tester.element(find.byType(MobileHuddleShell)),
            ).read(communityTransitionProvider).run().then((_) {
              transitionCompleted = true;
            });
        await tester.pump();

        expect(transitionCompleted, isFalse);
        createGate.complete();
        await transition;

        expect(archivedChannelId, isNotNull);
        expect(
          relaySession.publishedKinds,
          isNot(contains(EventKind.huddleStarted)),
        );
        await tester.pump(const Duration(seconds: 1));
      },
    );

    testWidgets(
      'keeps an admitted iOS Huddle active across pause and resume until detach',
      (tester) async {
        final media = _HuddleTestMedia();
        final transport = _HuddleTestTransport();
        final relay = _ReconnectingRelaySession();

        await tester.pumpWidget(
          _buildTestable(
            messages: [],
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relay,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final lifecycle =
            container.read(appLifecycleProvider.notifier)
                as _TestAppLifecycleNotifier;
        await container
            .read(mobileHuddleControllerProvider.notifier)
            .join(
              parentChannelId: _channelId,
              ephemeralChannelId: _huddleChannelId,
              startedBy: 'desktop',
              startedEventId: 'active-call',
            );
        expect(container.read(huddleSessionProvider).isConnected, isTrue);

        lifecycle.setLifecycle(AppLifecycleState.paused);
        relay.onAppPaused();
        await tester.pump(const Duration(minutes: 1));
        expect(
          container.read(relaySessionProvider).status,
          SessionStatus.disconnected,
        );
        expect(container.read(huddleSessionProvider).isConnected, isTrue);
        expect(media.state.phase, HuddleMediaPhase.active);
        expect(transport.state.phase, HuddleTransportPhase.connected);

        lifecycle.setLifecycle(AppLifecycleState.resumed);
        await tester.pump();
        expect(container.read(huddleSessionProvider).isConnected, isTrue);

        lifecycle.setLifecycle(AppLifecycleState.detached);
        await media.stopStarted.future;
        await tester.pump();
        expect(container.read(huddleSessionProvider).isInSession, isFalse);
        expect(media.state.phase, HuddleMediaPhase.stopped);
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    testWidgets(
      'leaving an iOS Huddle stops audio and removes membership after reconnect',
      (tester) async {
        final media = _HuddleTestMedia();
        final transport = _HuddleTestTransport();
        final relay = _ReconnectingRelaySession(
          initialStatus: SessionStatus.connected,
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [],
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relay,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final controller = container.read(
          mobileHuddleControllerProvider.notifier,
        );
        await controller.join(
          parentChannelId: _channelId,
          ephemeralChannelId: _huddleChannelId,
          startedBy: 'desktop',
          startedEventId: 'active-call',
        );
        relay.setReconnecting();
        await controller.leave();
        expect(media.state.phase, HuddleMediaPhase.stopped);
        expect(relay.publishedKinds, isNot(contains(9022)));

        relay.connect();
        await tester.pumpAndSettle();
        expect(relay.publishedKinds.where((kind) => kind == 9022), [9022]);
        expect(relay.publishedKinds, isNot(contains(EventKind.huddleEnded)));
        // Let the relay fixture's channel-list subscription settle.
        await tester.pump(const Duration(milliseconds: 500));
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    testWidgets(
      'community transition leaves a newer call without waiting for old cleanup',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final oldMedia = _HuddleTestMedia();
        final currentMedia = _HuddleTestMedia();
        final nextMedia = _HuddleTestMedia();
        final media = Queue<_HuddleTestMedia>.of([
          oldMedia,
          currentMedia,
          nextMedia,
        ]);
        final transports = Queue<_HuddleTestTransport>.of([
          _HuddleTestTransport(),
          _HuddleTestTransport(),
          _HuddleTestTransport(),
        ]);
        final oldHumanCount = Completer<int>();
        var humanCountCalls = 0;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'background-transition-call',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: _ReconnectingRelaySession(),
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) {
              humanCountCalls++;
              return humanCountCalls == 1
                  ? oldHumanCount.future
                  : Future.value(2);
            },
            huddleMediaFactory: media.removeFirst,
            huddleTransportFactory: (_) => transports.removeFirst(),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final lifecycle = container.read(appLifecycleProvider.notifier);
        expect(lifecycle, isA<_TestAppLifecycleNotifier>());
        (lifecycle as _TestAppLifecycleNotifier).setLifecycle(
          AppLifecycleState.paused,
        );
        await oldMedia.stopStarted.future;
        await tester.pump();
        await container
            .read(mobileHuddleControllerProvider.notifier)
            .join(
              parentChannelId: _channelId,
              ephemeralChannelId: _huddleChannelId,
              startedBy: 'desktop',
              startedEventId: 'background-transition-call',
            );

        var transitionCompleted = false;
        final transition = container
            .read(communityTransitionProvider)
            .run()
            .then((_) => transitionCompleted = true);
        await tester.pump();
        expect(transitionCompleted, isTrue);

        await transition;

        expect(currentMedia.state.phase, HuddleMediaPhase.stopped);
        expect(container.read(huddleSessionProvider).isInSession, isFalse);
        lifecycle.setLifecycle(AppLifecycleState.resumed);
        await container
            .read(mobileHuddleControllerProvider.notifier)
            .join(
              parentChannelId: _channelId,
              ephemeralChannelId: _huddleChannelId,
              startedBy: 'desktop',
              startedEventId: 'next-community-call',
            );
        lifecycle.setLifecycle(AppLifecycleState.paused);
        await nextMedia.stopStarted.future;
        await tester.pump();
        expect(nextMedia.state.phase, HuddleMediaPhase.stopped);
        oldHumanCount.complete(2);
        await tester.pump();
      },
    );

    testWidgets(
      'community transition cancels failed-session lifecycle cleanup',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final media = _HuddleTestMedia();
        final humanCount = Completer<int>();
        String? leftChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'failed-call-transition',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: _ReconnectingRelaySession(),
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) => humanCount.future,
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (channelId) async => leftChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        media.emitFailure();
        await tester.pump();
        for (var attempt = 0; attempt < 20; attempt++) {
          await tester.pump();
        }
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        var transitionCompleted = false;
        final transition = container
            .read(communityTransitionProvider)
            .run()
            .then((_) => transitionCompleted = true);
        await tester.pump();

        expect(transitionCompleted, isTrue);
        expect(leftChannelId, isNull);
        humanCount.complete(2);
        await transition;

        await tester.pump();
        expect(leftChannelId, isNull);
      },
    );

    testWidgets(
      'background relay pause awaits failed-session lifecycle cleanup',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final media = _HuddleTestMedia();
        final humanCount = Completer<int>();
        final relaySession = _ReconnectingRelaySession();
        String? leftChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'failed-call-background',
                kind: EventKind.huddleStarted,
                pubkey: 'desktop',
                createdAt: now,
              ),
            ],
            users: const {
              'desktop': UserProfile(pubkey: 'desktop'),
              'self': UserProfile(pubkey: 'self'),
            },
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) => humanCount.future,
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (channelId) async => leftChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        media.emitFailure();
        await tester.pump();
        relaySession.onAppPaused();
        await tester.pump(const Duration(seconds: 5));
        await tester.pump();

        expect(relaySession.state.status, SessionStatus.reconnecting);
        expect(leftChannelId, isNull);

        humanCount.complete(2);
        for (
          var attempt = 0;
          attempt < 20 &&
              relaySession.state.status != SessionStatus.disconnected;
          attempt++
        ) {
          await tester.pump();
        }

        expect(leftChannelId, _huddleChannelId);
        expect(relaySession.state.status, SessionStatus.disconnected);
      },
    );

    testWidgets(
      'iOS pause keeps an earlier Huddle leave publishing before the relay pauses',
      (tester) async {
        final humanCount = Completer<int>();
        final media = Queue<_HuddleTestMedia>.of([
          _HuddleTestMedia(),
          _HuddleTestMedia(),
        ]);
        final transports = Queue<_HuddleTestTransport>.of([
          _HuddleTestTransport(),
          _HuddleTestTransport(),
        ]);
        final relay = _ReconnectingRelaySession(
          initialStatus: SessionStatus.connected,
        );
        final leaves = <(String, SessionStatus)>[];

        await tester.pumpWidget(
          _buildTestable(
            messages: [],
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relay,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) => humanCount.future,
            huddleMediaFactory: media.removeFirst,
            huddleTransportFactory: (_) => transports.removeFirst(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onLeaveChannel: (channelId) async => leaves.add((
                channelId,
                ref.read(relaySessionProvider).status,
              )),
            ),
          ),
        );
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final lifecycle =
            container.read(appLifecycleProvider.notifier)
                as _TestAppLifecycleNotifier;
        final controller = container.read(
          mobileHuddleControllerProvider.notifier,
        );
        await controller.join(
          parentChannelId: _channelId,
          ephemeralChannelId: _huddleChannelId,
          startedBy: 'desktop',
          startedEventId: 'first-call',
        );
        final staleLeave = controller.leave();
        await tester.pump();
        final secondMedia = media.single;
        await controller.join(
          parentChannelId: _otherChannelId,
          ephemeralChannelId: _otherHuddleChannelId,
          startedBy: 'desktop',
          startedEventId: 'second-call',
        );
        expect(container.read(huddleSessionProvider).isConnected, isTrue);

        lifecycle.setLifecycle(AppLifecycleState.paused);
        relay.onAppPaused();
        await tester.pump(const Duration(seconds: 6));
        expect(
          container.read(relaySessionProvider).status,
          SessionStatus.connected,
        );

        humanCount.complete(2);
        await staleLeave;
        expect(leaves, [(_huddleChannelId, SessionStatus.connected)]);

        await tester.pump(const Duration(seconds: 1));
        expect(
          container.read(relaySessionProvider).status,
          SessionStatus.disconnected,
        );
        expect(
          container.read(huddleSessionProvider).ephemeralChannelId,
          _otherHuddleChannelId,
        );
        expect(secondMedia.state.phase, HuddleMediaPhase.active);
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump(const Duration(milliseconds: 100));
      },
      variant: TargetPlatformVariant.only(TargetPlatform.iOS),
    );

    testWidgets(
      'last-human leave superseded during count by another Huddle archives the old room',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final humanCount = Completer<int>();
        final media = Queue<_HuddleTestMedia>.of([
          _HuddleTestMedia(),
          _HuddleTestMedia(),
        ]);
        final transports = Queue<_HuddleTestTransport>.of([
          _HuddleTestTransport(),
          _HuddleTestTransport(),
        ]);
        final relaySession = _ReconnectingRelaySession();
        String? archivedChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'different-huddle-during-count',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {'self': UserProfile(pubkey: 'self')},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) => humanCount.future,
            huddleMediaFactory: media.removeFirst,
            huddleTransportFactory: (_) => transports.removeFirst(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final controller = container.read(
          mobileHuddleControllerProvider.notifier,
        );
        final staleLeave = controller.leave();
        await tester.pump();
        await controller.join(
          parentChannelId: _otherChannelId,
          ephemeralChannelId: _otherHuddleChannelId,
          startedBy: 'self',
          startedEventId: 'different-huddle-start',
        );
        humanCount.complete(1);
        await staleLeave;
        await tester.pump();

        expect(relaySession.publishedKinds, contains(EventKind.huddleEnded));
        expect(archivedChannelId, _huddleChannelId);
        expect(
          container.read(huddleSessionProvider).ephemeralChannelId,
          _otherHuddleChannelId,
        );
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump(const Duration(milliseconds: 100));
      },
    );

    testWidgets(
      'last-human leave superseded during end publish by another Huddle archives the old room',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final endPublishGate = Completer<void>();
        final media = Queue<_HuddleTestMedia>.of([
          _HuddleTestMedia(),
          _HuddleTestMedia(),
        ]);
        final transports = Queue<_HuddleTestTransport>.of([
          _HuddleTestTransport(),
          _HuddleTestTransport(),
        ]);
        final relaySession = _ReconnectingRelaySession(
          huddleEndPublishGate: endPublishGate.future,
        );
        String? archivedChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'different-huddle-during-end',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {'self': UserProfile(pubkey: 'self')},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) async => 1,
            huddleMediaFactory: media.removeFirst,
            huddleTransportFactory: (_) => transports.removeFirst(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final controller = container.read(
          mobileHuddleControllerProvider.notifier,
        );
        final staleLeave = controller.leave();
        await relaySession.huddleEndPublishStarted.future;
        await controller.join(
          parentChannelId: _otherChannelId,
          ephemeralChannelId: _otherHuddleChannelId,
          startedBy: 'self',
          startedEventId: 'different-huddle-start',
        );
        endPublishGate.complete();
        await staleLeave;
        await tester.pump();

        expect(relaySession.publishedKinds, contains(EventKind.huddleEnded));
        expect(archivedChannelId, _huddleChannelId);
        expect(
          container.read(huddleSessionProvider).ephemeralChannelId,
          _otherHuddleChannelId,
        );
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump(const Duration(milliseconds: 100));
      },
    );

    testWidgets(
      'last-human leave superseded by same-Huddle rejoin cannot archive it',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final endPublishGate = Completer<void>();
        final media = Queue<_HuddleTestMedia>.of([
          _HuddleTestMedia(),
          _HuddleTestMedia(),
        ]);
        final transports = Queue<_HuddleTestTransport>.of([
          _HuddleTestTransport(),
          _HuddleTestTransport(),
        ]);
        final relaySession = _ReconnectingRelaySession(
          huddleEndPublishGate: endPublishGate.future,
        );
        String? archivedChannelId;
        final messages = _FakeMessagesNotifier([
          _huddleMsg(
            id: 'last-human-rejoin',
            kind: EventKind.huddleStarted,
            pubkey: 'self',
            createdAt: now,
          ),
        ]);

        await tester.pumpWidget(
          _buildTestable(
            messagesNotifier: messages,
            messages: [
              _huddleMsg(
                id: 'last-human-rejoin',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {'self': UserProfile(pubkey: 'self')},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) async => 1,
            huddleMediaFactory: media.removeFirst,
            huddleTransportFactory: (_) => transports.removeFirst(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final controller = container.read(
          mobileHuddleControllerProvider.notifier,
        );
        final staleLeave = controller.leave();
        await relaySession.huddleEndPublishStarted.future;
        final rejoin = controller.join(
          parentChannelId: _channelId,
          ephemeralChannelId: _huddleChannelId,
          startedBy: 'self',
          startedEventId: 'last-human-rejoin',
        );
        endPublishGate.complete();
        await staleLeave;
        await rejoin;
        await tester.pump();

        messages.setMessages([
          _huddleMsg(
            id: 'last-human-rejoin',
            kind: EventKind.huddleStarted,
            pubkey: 'self',
            createdAt: now,
          ),
          _huddleMsg(
            id: 'rejoin-ended',
            kind: EventKind.huddleEnded,
            pubkey: 'self',
            createdAt: now + 1,
          ),
        ]);
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const ValueKey('huddle-minimize')));
        await tester.pumpAndSettle();
        expect(find.widgetWithText(FilledButton, 'Open'), findsOneWidget);
        expect(find.widgetWithText(FilledButton, 'View'), findsNothing);
        expect(relaySession.publishedKinds, contains(EventKind.huddleEnded));
        expect(archivedChannelId, isNull);
        expect(container.read(huddleSessionProvider).isConnected, isTrue);
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump(const Duration(milliseconds: 100));
      },
    );

    for (final pending in ['count', 'end']) {
      testWidgets('community transition cancels pending Huddle $pending', (
        tester,
      ) async {
        final count = Completer<int>();
        final end = Completer<void>();
        final stop = Completer<void>();
        final media = _HuddleTestMedia(stopGate: stop.future);
        final relay = _ReconnectingRelaySession(
          huddleEndPublishGate: end.future,
        );
        String? archived;
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'transition',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
              ),
            ],
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relay,
            huddleCurrentPubkey: 'self',
            huddleHumanCountLoader: (_) =>
                pending == 'count' ? count.future : Future.value(1),
            huddleMediaFactory: () => media,
            huddleTransportFactory: (_) => _HuddleTestTransport(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (id) async => archived = id,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final leaving = container
            .read(mobileHuddleControllerProvider.notifier)
            .leave();
        await media.stopStarted.future;
        if (pending == 'end') {
          stop.complete();
          await relay.huddleEndPublishStarted.future;
        }
        var transitioned = false;
        final transition = container
            .read(communityTransitionProvider)
            .run()
            .then((_) => transitioned = true);
        await tester.pump();
        if (pending == 'count') {
          expect(
            transitioned,
            isFalse,
            reason: 'local audio teardown still owns the barrier',
          );
          stop.complete();
        }
        await transition;
        await tester.pump();
        expect(
          transitioned,
          isTrue,
          reason: 'remote cleanup must not own the barrier',
        );
        await transition;
        count.complete(1);
        end.complete();
        await leaving;
        expect(archived, isNull);
        if (pending == 'count') {
          expect(relay.publishedKinds, isNot(contains(EventKind.huddleEnded)));
        }
        expect(container.read(huddleSessionProvider).isInSession, isFalse);
      });
    }

    testWidgets(
      'creator end publish superseded by rejoin cannot archive new admission',
      (tester) async {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final endPublishGate = Completer<void>();
        final media = Queue<_HuddleTestMedia>.of([
          _HuddleTestMedia(),
          _HuddleTestMedia(),
        ]);
        final transports = Queue<_HuddleTestTransport>.of([
          _HuddleTestTransport(),
          _HuddleTestTransport(),
        ]);
        final relaySession = _ReconnectingRelaySession(
          huddleEndPublishGate: endPublishGate.future,
        );
        String? archivedChannelId;

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'stale-creator-end',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: now,
              ),
            ],
            users: const {'self': UserProfile(pubkey: 'self')},
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            relaySessionNotifier: relaySession,
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: media.removeFirst,
            huddleTransportFactory: (_) => transports.removeFirst(),
            createChannelActions: (ref) => _FakeChannelActions(
              ref,
              onArchiveChannel: (channelId) async =>
                  archivedChannelId = channelId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();

        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final controller = container.read(
          mobileHuddleControllerProvider.notifier,
        );
        final staleEnd = controller.end();
        await relaySession.huddleEndPublishStarted.future;
        final rejoin = controller.join(
          parentChannelId: _channelId,
          ephemeralChannelId: _huddleChannelId,
          startedBy: 'self',
          startedEventId: 'stale-creator-end',
        );
        endPublishGate.complete();
        await staleEnd;
        await rejoin;
        await tester.pump();

        expect(relaySession.publishedKinds, contains(EventKind.huddleEnded));
        expect(archivedChannelId, isNull);
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump(const Duration(milliseconds: 100));
      },
    );

    testWidgets(
      'views the original transcript and thread without cached room membership',
      (tester) async {
        final relay = _IdentityUpdateRelaySession();
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        await tester.pumpWidget(
          _buildTestable(
            signingPubkey: 'self',
            relaySessionNotifier: relay,
            channelsNotifier: _FakeChannelsNotifier([_testChannel]),
            messages: [
              _huddleMsg(
                id: 'ended-huddle-start',
                kind: EventKind.huddleStarted,
                createdAt: now,
              ),
              _huddleMsg(
                id: 'ended-huddle-end',
                kind: EventKind.huddleEnded,
                createdAt: now + 1,
              ),
            ],
            huddleMessages: [
              _textMsg(
                id: 'transcript',
                pubkey: 'alice',
                content: 'The transcript remains available.',
              ),
            ],
            huddleSummaries: {
              'transcript': const ChannelWindowThreadSummary(
                replyCount: 2,
                descendantCount: 2,
                lastReplyAt: 1001,
                participantPubkeys: ['alice'],
              ),
            },
            users: {
              'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();

        expect(find.text('Huddle ended'), findsOneWidget);
        final ended = tester.widget<FilledButton>(
          find.widgetWithText(FilledButton, 'View'),
        );
        expect(ended.onPressed, isNotNull);
        await tester.tap(find.widgetWithText(FilledButton, 'View'));
        await tester.pumpAndSettle();
        expect(find.text('The transcript remains available.'), findsOneWidget);
        relay.setConnectionStatus(SessionStatus.reconnecting);
        await tester.pumpAndSettle();
        expect(find.text('The transcript remains available.'), findsOneWidget);
        // Revalidation after reconnect keeps the open transcript mounted.
        final revalidation = Completer<void>();
        relay.huddleHistoryGate = revalidation.future;
        final transcriptList = tester.state(find.byType(Scrollable).last);
        relay.setConnectionStatus(SessionStatus.connected);
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 100));
        expect(find.text('The transcript remains available.'), findsOneWidget);
        revalidation.complete();
        relay.huddleHistoryGate = null;
        await tester.pumpAndSettle();
        expect(
          tester.state(find.byType(Scrollable).last),
          same(transcriptList),
        );
        relay.setConnectionStatus(SessionStatus.reconnecting);
        await tester.pumpAndSettle();
        relay.huddleHistoryError = Exception('connection reset');
        relay.setConnectionStatus(SessionStatus.connected);
        await tester.pumpAndSettle();
        expect(find.text('The transcript remains available.'), findsOneWidget);
        relay.huddleHistoryError = null;
        expect(find.widgetWithText(FilledButton, 'Join'), findsNothing);
        expect(find.byType(TextField), findsNothing);
        await tester.tap(
          find.byKey(const ValueKey('thread-summary-transcript')),
        );
        await tester.pumpAndSettle();
        final thread = tester.widget<ThreadDetailPage>(
          find.byType(ThreadDetailPage),
        );
        expect(thread.channelId, _huddleChannelId);
        expect(thread.threadHead.id, 'transcript');
        await tester.pageBack();
        await tester.pumpAndSettle();

        await tester.pageBack();
        await tester.pumpAndSettle();
        expect(find.widgetWithText(FilledButton, 'View'), findsOneWidget);
        final container = ProviderScope.containerOf(
          tester.element(find.byType(MobileHuddleShell)),
        );
        final channels =
            container.read(channelsProvider.notifier) as _FakeChannelsNotifier;
        channels.backingMembers = [];
        channels.setChannels([_testChannel]);
        await tester.pumpAndSettle();
        expect(find.widgetWithText(FilledButton, 'View'), findsOneWidget);
        // Reopening must check access before showing the already cached rows.
        relay.huddleHistoryError = Exception('restricted: not a member');
        await tester.tap(find.widgetWithText(FilledButton, 'View'));
        await tester.pumpAndSettle();
        expect(
          find.text('You no longer have access to this Huddle.'),
          findsOneWidget,
        );
        expect(find.text('The transcript remains available.'), findsNothing);
        expect(find.widgetWithText(FilledButton, 'Retry'), findsNothing);
      },
    );

    testWidgets('a known member reopens a loaded transcript while offline', (
      tester,
    ) async {
      final relay = _IdentityUpdateRelaySession();
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      await tester.pumpWidget(
        _buildTestable(
          signingPubkey: 'self',
          relaySessionNotifier: relay,
          huddleHistoryMembership: true,
          messages: [
            _huddleMsg(
              id: 'ended-huddle-start',
              kind: EventKind.huddleStarted,
              createdAt: now,
            ),
            _huddleMsg(
              id: 'ended-huddle-end',
              kind: EventKind.huddleEnded,
              createdAt: now + 1,
            ),
          ],
          huddleMessages: [
            _textMsg(
              id: 'transcript',
              pubkey: 'alice',
              content: 'The transcript remains available.',
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, 'View'));
      await tester.pumpAndSettle();
      expect(find.text('The transcript remains available.'), findsOneWidget);
      await tester.pageBack();
      await tester.pumpAndSettle();

      relay.setConnectionStatus(SessionStatus.reconnecting);
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, 'View'));
      await tester.pumpAndSettle();
      expect(find.text('The transcript remains available.'), findsOneWidget);
      expect(find.widgetWithText(FilledButton, 'Retry'), findsNothing);
    });

    for (final huddleEvent in [
      (kind: EventKind.huddleStarted, action: 'started a huddle'),
      (kind: EventKind.huddleEnded, action: 'ended the huddle'),
    ]) {
      testWidgets(
        '${huddleEvent.action} is represented by its card without a notice',
        (tester) async {
          await tester.pumpWidget(
            _buildTestable(
              messages: [
                if (huddleEvent.kind == EventKind.huddleEnded)
                  _huddleMsg(
                    id: 'represented-start',
                    kind: EventKind.huddleStarted,
                    createdAt: 900,
                  ),
                _textMsg(
                  id: 'regular-message',
                  pubkey: 'alice',
                  content: 'Regular message',
                  createdAt: 1000,
                ),
                _huddleMsg(
                  id: 'huddle-message',
                  kind: huddleEvent.kind,
                  pubkey: 'bob',
                  createdAt: 1010,
                ),
              ],
              users: {
                'alice': const UserProfile(
                  pubkey: 'alice',
                  displayName: 'Alice',
                ),
                'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
              },
            ),
          );
          await tester.pumpAndSettle();

          final regularRow = find.byKey(
            const ValueKey('message-row-regular-message'),
          );
          final huddleRow = find.byKey(
            const ValueKey('system-message-row-huddle-message'),
          );
          expect(regularRow, findsOneWidget);
          expect(findRichText(huddleEvent.action), findsNothing);
          if (huddleEvent.kind == EventKind.huddleStarted) {
            expect(find.text('Huddle ended'), findsOneWidget);
            expect(
              find.descendant(
                of: huddleRow,
                matching: find.byType(AvatarImage),
              ),
              findsOneWidget,
            );
          } else {
            expect(huddleRow, findsNothing);
          }
        },
      );
    }

    testWidgets(
      'keeps membership and huddle rows separated from bubble messages',
      (tester) async {
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _textMsg(
                id: 'message-alice',
                pubkey: 'alice',
                content: 'First message',
                createdAt: 1000,
              ),
              _textMsg(
                id: 'message-bob',
                pubkey: 'bob',
                content: 'Second message',
                createdAt: 1010,
              ),
              _systemMsg(
                id: 'membership-carol',
                payload: {
                  'type': 'member_joined',
                  'actor': 'alice',
                  'target': 'carol',
                },
                createdAt: 1020,
              ),
              _huddleMsg(
                id: 'huddle-dave',
                kind: EventKind.huddleEnded,
                pubkey: 'dave',
                createdAt: 1030,
              ),
              _textMsg(
                id: 'message-erin',
                pubkey: 'erin',
                content: 'Third message',
                createdAt: 1040,
              ),
            ],
            users: {
              for (final name in ['alice', 'bob', 'carol', 'dave', 'erin'])
                name: UserProfile(pubkey: name, displayName: name),
            },
          ),
        );
        await tester.pumpAndSettle();

        final rows = [
          'message-row-message-alice',
          'message-row-message-bob',
          'system-message-row-membership-carol',
          'message-row-message-erin',
        ].map((key) => tester.getRect(find.byKey(ValueKey(key)))).toList();
        for (var index = 1; index < rows.length; index++) {
          expect(rows[index].top, greaterThanOrEqualTo(rows[index - 1].bottom));
        }
        for (final key in ['system-message-row-membership-carol']) {
          expect(
            find.descendant(
              of: find.byKey(ValueKey(key)),
              matching: find.byType(CircleAvatar),
            ),
            findsNothing,
          );
        }
      },
    );

    testWidgets('hides a self-join', (tester) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'member_joined', 'actor': 'bob', 'target': 'bob'},
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob')},
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('system-message-row-sys1')),
        findsNothing,
      );
      expect(findRichText('joined the conversation'), findsNothing);
    });

    testWidgets('opens a profile sheet from a membership activity name', (
      tester,
    ) async {
      const alicePubkey =
          'a11ce00000000000000000000000000000000000000000000000000000000000';
      const bobPubkey =
          'b0b0000000000000000000000000000000000000000000000000000000000000';
      // Not a valid hex public key — the sheet must surface a neutral label
      // and refuse to copy it rather than leaking the raw string.
      const invalidPubkey = 'bob-not-a-real-pubkey';
      final clipboardTexts = <String>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(SystemChannels.platform, (call) async {
            if (call.method == 'Clipboard.setData') {
              clipboardTexts.add((call.arguments as Map)['text'] as String);
            }
            return null;
          });
      addTearDown(
        () => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(SystemChannels.platform, null),
      );

      // Both scenarios share this sheet workflow — a keyed remount so the
      // second [ProviderScope] (and its user-cache override) is fresh.
      Widget sheetHost(
        String scenario,
        String target, {
        Map<String, UserProfile> users = const {},
      }) => KeyedSubtree(
        key: ValueKey('sheet-$scenario'),
        child: _buildTestable(
          messages: [
            _systemMsg(
              id: 'sys-membership-avatar-$scenario',
              payload: {
                'type': 'member_joined',
                'actor': alicePubkey,
                'target': target,
              },
            ),
          ],
          users: users,
        ),
      );

      // A valid identity: the sheet copies the full canonical npub.
      await tester.pumpWidget(
        sheetHost(
          'valid',
          bobPubkey,
          users: {
            alicePubkey: const UserProfile(
              pubkey: alicePubkey,
              displayName: 'Alice',
            ),
            bobPubkey: const UserProfile(pubkey: bobPubkey, displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('system-message-author-$bobPubkey')),
      );
      await tester.pumpAndSettle();

      expect(find.text('Copy public key'), findsOneWidget);
      // The full hex key is never rendered in the sheet.
      expect(find.text(alicePubkey), findsNothing);
      expect(find.text(bobPubkey), findsNothing);
      expect(find.byType(UserProfileSheet), findsOneWidget);

      await tester.ensureVisible(find.text('Copy public key'));
      await tester.pumpAndSettle();
      final copyAction = find
          .ancestor(
            of: find.text('Copy public key'),
            matching: find.byType(GestureDetector),
          )
          .last;
      tester.widget<GestureDetector>(copyAction).onTap!();
      await tester.pump();
      await tester.pump();
      expect(find.text('Public key copied'), findsOneWidget);
      // The clipboard receives the full canonical npub — never the raw hex.
      expect(clipboardTexts, [
        'npub1kzcqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq0euyv8',
      ]);

      await tester.tap(find.byTooltip('Close sheet'));
      await tester.pumpAndSettle();

      // An invalid identity through the same workflow: neutral label,
      // disabled copy, and no second clipboard write.
      await tester.pumpWidget(
        sheetHost(
          'invalid',
          invalidPubkey,
          users: {
            alicePubkey: const UserProfile(
              pubkey: alicePubkey,
              displayName: 'Alice',
            ),
          },
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('system-message-author-$invalidPubkey')),
      );
      await tester.pumpAndSettle();

      expect(find.text('Copy public key'), findsOneWidget);
      // Malformed identity → neutral label, never truncated raw input.
      expect(
        find.descendant(
          of: find.byType(UserProfileSheet),
          matching: find.text('Unknown identity'),
        ),
        findsOneWidget,
      );
      expect(find.text(invalidPubkey), findsNothing);
      // The copy tile is disabled and exposes no tap handler.
      final disabledCopyAction = find
          .ancestor(
            of: find.text('Copy public key'),
            matching: find.byType(GestureDetector),
          )
          .last;
      expect(tester.widget<GestureDetector>(disabledCopyAction).onTap, isNull);
      final copySemantics = find
          .ancestor(
            of: find.text('Copy public key'),
            matching: find.byType(Semantics),
          )
          .first;
      expect(
        tester.widget<Semantics>(copySemantics).properties.enabled,
        isFalse,
      );

      await tester.tap(disabledCopyAction, warnIfMissed: false);
      await tester.pump();
      await tester.pump();
      expect(find.text('Public key copied'), findsNothing);
      // The valid scenario's npub is still the only clipboard write.
      expect(clipboardTexts, hasLength(1));

      await tester.tap(find.byTooltip('Close sheet'));
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 2));

      expect(tester.takeException(), isNull);
    });

    testWidgets(
      'profile sheet heading falls back to the compact npub for blank cached names',
      (tester) async {
        const alicePubkey =
            'a11ce00000000000000000000000000000000000000000000000000000000000';
        const bobPubkey =
            'b0b0000000000000000000000000000000000000000000000000000000000000';

        // The membership row opens the sheet for the joined member (bob).
        // His cached display name is relay-valid but blank (empty and
        // whitespace-only), so the heading must resolve through the shared
        // nonblank-name label contract — the compact npub of the b0b key,
        // never a blank heading. Keyed remounts keep each ProviderScope
        // (and its user-cache override) fresh between scenarios.
        for (final blankName in const ['', '   ']) {
          await tester.pumpWidget(
            KeyedSubtree(
              key: ValueKey('blank-name-sheet-${blankName.length}'),
              child: _buildTestable(
                messages: [
                  _systemMsg(
                    id: 'sys-membership-blank-${blankName.length}',
                    payload: {
                      'type': 'member_joined',
                      'actor': alicePubkey,
                      'target': bobPubkey,
                    },
                  ),
                ],
                users: {
                  alicePubkey: const UserProfile(
                    pubkey: alicePubkey,
                    displayName: 'Alice',
                  ),
                  bobPubkey: UserProfile(
                    pubkey: bobPubkey,
                    displayName: blankName,
                  ),
                },
              ),
            ),
          );
          await tester.pumpAndSettle();

          await tester.tap(
            find.byKey(const ValueKey('system-message-author-$bobPubkey')),
          );
          await tester.pumpAndSettle();

          expect(find.byType(UserProfileSheet), findsOneWidget);
          expect(
            find.descendant(
              of: find.byType(UserProfileSheet),
              matching: find.text(blankName),
            ),
            findsNothing,
          );
          expect(
            find.descendant(
              of: find.byType(UserProfileSheet),
              matching: find.text('npub1kzc…uyv8'),
            ),
            findsOneWidget,
          );
          // The full hex key is never rendered either.
          expect(find.text(bobPubkey), findsNothing);

          await tester.tap(find.byTooltip('Close sheet'));
          await tester.pumpAndSettle();
        }

        expect(tester.takeException(), isNull);
      },
    );

    testWidgets('malformed huddle start keeps its fallback activity row', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            const NostrEvent(
              id: 'malformed-huddle',
              pubkey: 'alice',
              createdAt: 1000,
              kind: EventKind.huddleStarted,
              tags: [
                ['h', _channelId],
              ],
              content: '{}',
              sig: '',
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('activity-card-malformed-huddle')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('huddle-activity-malformed-huddle')),
        findsNothing,
      );
    });

    testWidgets(
      'Huddle speaking ring resolves the portrait thumbnail while idle',
      (tester) async {
        // At 2.625x the 88 pt portrait (231 px) fits the 240 px thumbnail
        // cutoff, so a ring laid out any larger would fetch the original.
        const dpr = 2.625;
        tester.view.devicePixelRatio = dpr;
        tester.view.physicalSize = const Size(420 * dpr, 800 * dpr);
        addTearDown(tester.view.reset);
        final users = _FakeUserCacheNotifier(const {});
        final transport = _HuddleTestTransport(
          peers: const {
            1: HuddlePeer(pubkey: 'desktop', peerIndex: 1, epoch: 0),
            2: HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0),
            3: HuddlePeer(pubkey: 'guest', peerIndex: 3, epoch: 0),
          },
        );
        final urls = <String>[];
        final client = http_testing.MockClient((request) async {
          urls.add(request.url.path);
          return http.Response.bytes(_transparentPng, 200);
        });
        addTearDown(client.close);
        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'avatar-network-probe',
                kind: EventKind.huddleStarted,
                pubkey: 'self',
                createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
              ),
            ],
            disableAnimations: true,
            userCacheNotifier: users,
            mediaClient: client,
            relayConfigNotifier: _HuddleRelayConfigNotifier(),
            huddleCurrentPubkey: 'self',
            huddleMediaFactory: _HuddleTestMedia.new,
            huddleTransportFactory: (_) => transport,
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.widgetWithText(FilledButton, 'Join'));
        await tester.pumpAndSettle();
        final pubkey = ['desktop', 'guest'].singleWhere(
          (pubkey) =>
              (tester
                          .getSize(
                            find.byKey(ValueKey('huddle-avatar-image-$pubkey')),
                          )
                          .width -
                      88)
                  .abs() <
              0.01,
        );
        final hash = 'b' * 64;
        users.replace(
          UserProfile(
            pubkey: pubkey,
            avatarUrl: 'https://relay.example/media/$hash.png',
          ),
        );
        await tester.pumpAndSettle();
        expect(urls.toSet(), {'/media/$hash.thumb.webp'});
        expect(
          tester.getSize(
            find.descendant(
              of: find.byKey(ValueKey('huddle-speaking-halo-$pubkey')),
              matching: find.byType(AvatarImage),
            ),
          ),
          tester.getSize(find.byKey(ValueKey('huddle-avatar-image-$pubkey'))),
        );
      },
    );

    testWidgets('opens a profile sheet from a huddle card avatar', (
      tester,
    ) async {
      final semantics = tester.ensureSemantics();
      final alice = 'a' * 64;

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _huddleMsg(
              id: 'sys-huddle-avatar',
              kind: EventKind.huddleStarted,
              pubkey: alice,
            ),
          ],
          users: {alice: UserProfile(pubkey: alice, displayName: 'Alice')},
        ),
      );
      await tester.pumpAndSettle();

      final action = tester.getSemantics(
        find.bySemanticsLabel('Open Alice profile'),
      );
      expect(action.getSemanticsData().flagsCollection.isButton, isTrue);
      expect(action.getSemanticsData().hasAction(SemanticsAction.tap), isTrue);
      tester.binding.renderViews.single.owner!.semanticsOwner!.performAction(
        action.id,
        SemanticsAction.tap,
      );
      semantics.dispose();
      await tester.pumpAndSettle();

      expect(find.text('Copy public key'), findsOneWidget);
      expect(find.byType(UserProfileSheet), findsOneWidget);
      expect(
        find.descendant(
          of: find.byType(UserProfileSheet),
          matching: find.text('Alice'),
        ),
        findsWidgets,
      );
    });

    testWidgets(
      'profile sheet shows the poster before autoplay and restores it on tap',
      (tester) async {
        const posterUrl = 'https://relay.example/media/alice-poster.png';
        const animationUrl = 'https://relay.example/media/alice-avatar.png';
        final profileUrl =
            '$posterUrl#buzz-anim=${Uri.encodeComponent(animationUrl)}';
        final animationResponse = Completer<http.Response>();
        final mediaClient = http_testing.MockClient(
          (request) => request.url.toString() == animationUrl
              ? animationResponse.future
              : Future.value(http.Response.bytes(_transparentPng, 200)),
        );
        addTearDown(mediaClient.close);

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _huddleMsg(
                id: 'sys-huddle-animated-avatar',
                kind: EventKind.huddleStarted,
                pubkey: 'alice',
              ),
            ],
            users: {
              'alice': UserProfile(
                pubkey: 'alice',
                displayName: 'Alice',
                avatarUrl: profileUrl,
              ),
            },
            mediaClient: mediaClient,
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.byType(AvatarImage).first);
        await tester.pumpAndSettle();

        expect(find.byType(UserProfileSheet), findsOneWidget);
        expect(
          find.byKey(const ValueKey('progressive-animated-avatar-poster')),
          findsOneWidget,
        );
        expect(
          find.byKey(
            const ValueKey('progressive-animated-avatar-animation-loading'),
          ),
          findsOneWidget,
        );

        animationResponse.complete(http.Response.bytes(_transparentPng, 200));
        final animationReady = find.byKey(
          const ValueKey('progressive-animated-avatar-animation-ready'),
        );
        await WidgetHelpers.pumpUntilFound(tester, animationReady);
        await tester.pumpAndSettle();

        expect(animationReady, findsOneWidget);
        expect(
          find.byKey(const ValueKey('progressive-animated-avatar-poster')),
          findsNothing,
        );

        await tester.tap(find.byKey(const ValueKey('selected-profile-avatar')));
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('progressive-animated-avatar-animation')),
          findsNothing,
        );
        expect(
          tester
              .widget<MediaImage>(
                find.descendant(
                  of: find.byKey(const ValueKey('selected-profile-avatar')),
                  matching: find.byType(MediaImage),
                ),
              )
              .url,
          posterUrl,
        );

        await tester.tap(find.byKey(const ValueKey('selected-profile-avatar')));
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('progressive-animated-avatar-animation')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('progressive-animated-avatar-poster')),
          findsNothing,
        );
      },
    );

    testWidgets('opens a profile sheet from an activity name', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _systemMsg(
              id: 'sys-removed-avatar',
              payload: {
                'type': 'member_removed',
                'actor': 'alice',
                'target': 'bob',
              },
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(
        find.byKey(const ValueKey('system-message-author-alice')),
      );
      await tester.pumpAndSettle();

      expect(find.text('Copy public key'), findsOneWidget);
      expect(find.byType(UserProfileSheet), findsOneWidget);
    });

    testWidgets('renders member_joined (added by other) system event', (
      tester,
    ) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'member_joined', 'actor': 'alice', 'target': 'bob'},
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Bob'), findsOneWidget);
      final addedAction = findRichText('added ');
      expect(addedAction, findsOneWidget);
      expect(find.text('Alice added Bob to the conversation'), findsNothing);
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('channel-message-list')),
          matching: find.byType(CircleAvatar),
        ),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('system-message-username-bob')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('system-message-timestamp-bob')),
        findsNothing,
      );
      final card = find.byKey(const ValueKey('activity-card-sys1'));
      expect(
        find.descendant(of: card, matching: find.byType(Icon)),
        findsNothing,
      );
      final actor = find.byKey(const ValueKey('system-message-author-alice'));
      final target = find.byKey(const ValueKey('system-message-author-bob'));
      expect(tester.getCenter(actor).dx, lessThan(tester.getCenter(target).dx));
      expect(findRichText(' to the conversation'), findsOneWidget);
      await tester.tap(target);
      await tester.pumpAndSettle();
      expect(find.byType(UserProfileSheet), findsOneWidget);
      Navigator.of(tester.element(find.byType(UserProfileSheet))).pop();
      await tester.pumpAndSettle();
      final addedText = tester.widget<RichText>(addedAction);
      expect(effectiveFontSizeForText(addedText.text, 'added '), 12);
    });

    for (final removal in [false, true]) {
      testWidgets(
        'limits activity names and opens all members, removal=$removal',
        (tester) async {
          final messages = [
            _systemMsg(
              id: 'sys1',
              payload: {
                'type': removal ? 'member_removed' : 'member_joined',
                'actor': 'alice',
                'target': 'bob',
              },
              createdAt: 1000,
            ),
            _systemMsg(
              id: 'sys2',
              payload: {
                'type': removal ? 'member_removed' : 'member_joined',
                'actor': 'alice',
                'target': 'carol',
              },
              createdAt: 1060,
            ),
            _systemMsg(
              id: 'sys3',
              payload: {
                'type': removal ? 'member_removed' : 'member_joined',
                'actor': 'alice',
                'target': 'dave',
              },
              createdAt: 1120,
            ),
            _systemMsg(
              id: 'sys4',
              payload: {
                'type': removal ? 'member_removed' : 'member_joined',
                'actor': 'alice',
                'target': 'erin',
              },
              createdAt: 1180,
            ),
            _systemMsg(
              id: 'sys5',
              payload: {
                'type': removal ? 'member_removed' : 'member_joined',
                'actor': 'alice',
                'target': 'frank',
              },
              createdAt: 1240,
            ),
          ];

          await tester.pumpWidget(
            _buildTestable(
              messages: messages,
              users: {
                'alice': const UserProfile(
                  pubkey: 'alice',
                  displayName: 'Alice',
                ),
                'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
                'carol': const UserProfile(
                  pubkey: 'carol',
                  displayName: 'Carol',
                ),
                'dave': const UserProfile(pubkey: 'dave', displayName: 'Dave'),
                'erin': const UserProfile(pubkey: 'erin', displayName: 'Erin'),
                'frank': const UserProfile(
                  pubkey: 'frank',
                  displayName: 'Frank',
                ),
              },
            ),
          );
          await tester.pumpAndSettle();

          expect(find.text('Bob'), findsOneWidget);
          for (final pubkey in ['alice', 'bob', 'carol']) {
            final name = find.byKey(ValueKey('system-message-author-$pubkey'));
            expect(name, findsOneWidget);
            expect(
              tester.widget<Text>(name).style?.fontWeight,
              FontWeight.w400,
            );
          }
          expect(find.text('Dave'), findsNothing);
          expect(find.text('Erin'), findsNothing);
          expect(find.text('Frank'), findsNothing);
          expect(findRichText('and 3 others'), findsOneWidget);
          expect(
            tester.widget<Text>(find.text('See all')).style?.fontWeight,
            FontWeight.w600,
          );
          await tester.tap(find.text('See all'));
          await tester.pumpAndSettle();
          expect(
            find.text(removal ? 'Removed members' : 'Added members'),
            findsOneWidget,
          );
          for (final pubkey in ['bob', 'carol', 'dave', 'erin', 'frank']) {
            final tile = find.byKey(ValueKey('activity-member-$pubkey'));
            await tester.ensureVisible(tile);
            await tester.tap(tile);
            await tester.pumpAndSettle();
            expect(
              tester
                  .widget<UserProfileSheet>(find.byType(UserProfileSheet))
                  .pubkey,
              pubkey,
            );
            await tester.tap(find.byTooltip('Close sheet').last);
            await tester.pumpAndSettle();
          }
        },
      );
    }

    testWidgets('hides self-joins and leaves and collapses the rest', (
      tester,
    ) async {
      NostrEvent change(String id, Map<String, Object> payload, int at) =>
          _systemMsg(id: id, payload: payload, createdAt: at);
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            change('sys1', {
              'type': 'member_joined',
              'actor': 'alice',
              'target': 'alice',
            }, 1000),
            change('sys2', {
              'type': 'member_joined',
              'actor': 'carol',
              'target': 'bob',
            }, 1600),
            // A normal Leave (kind 9022) carries only the actor.
            change('sys3', {'type': 'member_left', 'actor': 'dave'}, 2200),
            // Removing yourself (kind 9001) also names the target.
            change('sys4', {
              'type': 'member_left',
              'actor': 'erin',
              'target': 'erin',
            }, 2800),
            // Hours later, by a different adder and a remover.
            change('sys5', {
              'type': 'member_joined',
              'actor': 'alice',
              'target': 'frank',
            }, 2800 + 5 * 3600),
            change('sys6', {
              'type': 'member_removed',
              'actor': 'carol',
              'target': 'gina',
            }, 2900 + 5 * 3600),
          ],
          users: {
            for (final name in [
              'alice',
              'bob',
              'carol',
              'dave',
              'erin',
              'frank',
              'gina',
            ])
              name: UserProfile(pubkey: name, displayName: name),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('system-message-row-sys2')),
        findsOneWidget,
      );
      for (final id in ['sys1', 'sys3', 'sys4', 'sys5', 'sys6']) {
        expect(find.byKey(ValueKey('system-message-row-$id')), findsNothing);
      }
      expect(findRichText('joined the conversation'), findsNothing);
      expect(findRichText('left the conversation'), findsNothing);
      expect(findRichText(' were added · '), findsOneWidget);
      expect(findRichText(' was removed'), findsOneWidget);
      for (final name in ['bob', 'gina', '1 other']) {
        expect(find.text(name), findsOneWidget);
      }

      await tester.tap(find.text('1 other'));
      await tester.pumpAndSettle();
      expect(find.text('Added members'), findsOneWidget);
      for (final pubkey in ['bob', 'frank']) {
        expect(find.byKey(ValueKey('activity-member-$pubkey')), findsOneWidget);
      }
    });

    testWidgets('a run across midnight leaves the next day its divider', (
      tester,
    ) async {
      final dayOne =
          DateTime(2026, 7, 14, 23, 50).millisecondsSinceEpoch ~/ 1000;
      final dayTwo = DateTime(2026, 7, 15, 9).millisecondsSinceEpoch ~/ 1000;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _systemMsg(
              id: 'sys1',
              payload: {
                'type': 'member_joined',
                'actor': 'alice',
                'target': 'bob',
              },
              createdAt: dayOne,
            ),
            _systemMsg(
              id: 'sys2',
              payload: {
                'type': 'member_joined',
                'actor': 'alice',
                'target': 'carol',
              },
              createdAt: dayTwo,
            ),
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'Morning',
              createdAt: dayTwo + 60,
            ),
          ],
          users: {
            for (final name in ['alice', 'bob', 'carol'])
              name: UserProfile(pubkey: name, displayName: name),
          },
        ),
      );
      await tester.pumpAndSettle();

      for (final timestamp in [dayOne, dayTwo]) {
        expect(
          find.descendant(
            of: find.byType(DayDivider),
            matching: find.text(formatDayHeading(timestamp)),
          ),
          findsOneWidget,
        );
      }
    });

    testWidgets('pages past a newest page of only hidden notices', (
      tester,
    ) async {
      final hiddenPage = [
        for (var i = 0; i < 5; i++)
          _systemMsg(
            id: 'join$i',
            payload: {
              'type': 'member_joined',
              'actor': 'user$i',
              'target': 'user$i',
            },
            createdAt: 2000 + i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        [],
        hasLoadedMessages: false,
        failOlderFetch: true,
        olderPages: [
          [
            _textMsg(
              id: 'old',
              pubkey: 'alice',
              content: 'Older chat',
              createdAt: 1000,
            ),
          ],
        ],
      );
      messagesNotifier.throwOlderFetch = true;
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          savedPreview: Future.value((
            events: hiddenPage,
            summaries: <String, ChannelWindowThreadSummary>{},
          )),
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();
      expect(messagesNotifier.fetchOlderCalls, 0);

      messagesNotifier.setMessages(hiddenPage);
      await tester.pumpAndSettle();

      // A thrown fetch pauses paging once, without retrying on its own.
      expect(messagesNotifier.fetchOlderCalls, 1);
      expect(find.text('No messages yet'), findsNothing);
      expect(find.text('Load earlier messages'), findsOneWidget);

      // So does a fetch that loads nothing, and each leaves a way to resume.
      messagesNotifier.throwOlderFetch = false;
      await tester.tap(find.text('Load earlier messages'));
      await tester.pumpAndSettle();
      expect(messagesNotifier.fetchOlderCalls, 2);
      expect(find.text('Load earlier messages'), findsOneWidget);

      messagesNotifier.failOlderFetch = false;
      await tester.tap(find.text('Load earlier messages'));
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 3);
      expect(findRichText('Older chat'), findsOneWidget);
    });

    testWidgets('stops automatic paging through hidden-only history', (
      tester,
    ) async {
      List<NostrEvent> hiddenPage(int page) => [
        for (var i = 0; i < 3; i++)
          _systemMsg(
            id: 'join$page-$i',
            payload: {
              'type': 'member_joined',
              'actor': 'user$page-$i',
              'target': 'user$page-$i',
            },
            createdAt: 10000 - page * 10 - i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        hiddenPage(0),
        olderPages: [
          for (var page = 1; page <= 7; page++) hiddenPage(page),
          [
            _textMsg(
              id: 'old',
              pubkey: 'alice',
              content: 'Older chat',
              createdAt: 1000,
            ),
          ],
        ],
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 5);
      expect(find.text('Load earlier messages'), findsOneWidget);

      await tester.tap(find.text('Load earlier messages'));
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 8);
      expect(findRichText('Older chat'), findsOneWidget);
    });

    testWidgets('keeps a way to older history while an agent types', (
      tester,
    ) async {
      List<NostrEvent> hiddenPage(int page) => [
        for (var i = 0; i < 3; i++)
          _systemMsg(
            id: 'join$page-$i',
            payload: {
              'type': 'member_joined',
              'actor': 'user$page-$i',
              'target': 'user$page-$i',
            },
            createdAt: 10000 - page * 10 - i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        hiddenPage(0),
        olderPages: [for (var page = 1; page <= 7; page++) hiddenPage(page)],
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          typing: [
            TypingEntry(
              pubkey: 'alice',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      for (var i = 0; i < 20; i++) {
        await tester.pump(const Duration(milliseconds: 50));
      }

      expect(messagesNotifier.fetchOlderCalls, 5);
      expect(find.text('Load earlier messages'), findsOneWidget);
      expect(
        find.byKey(const ValueKey('inline-agent-typing-alice')),
        findsOneWidget,
      );
    });

    testWidgets('caps hidden-only paging after one scroll', (tester) async {
      List<NostrEvent> hiddenPage(int page) => [
        for (var i = 0; i < 3; i++)
          _systemMsg(
            id: 'join$page-$i',
            payload: {
              'type': 'member_joined',
              'actor': 'user$page-$i',
              'target': 'user$page-$i',
            },
            createdAt: 10000 - page * 10 - i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'chat$i',
              pubkey: 'alice',
              content: 'Chat $i',
              createdAt: 20000 + i,
            ),
        ],
        olderPages: [for (var page = 1; page <= 20; page++) hiddenPage(page)],
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();
      final before = messagesNotifier.fetchOlderCalls;

      await tester.drag(
        find.byKey(const ValueKey('channel-message-list')),
        const Offset(0, 20000),
      );
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls - before, 5);
      expect(find.text('Load earlier messages'), findsOneWidget);
    });

    testWidgets('fills a short collapsed history without a scroll', (
      tester,
    ) async {
      // One collapsed row of additions fits the viewport, so clamping
      // physics accepts no scroll to page older history.
      List<NostrEvent> additions(int page) => [
        for (var i = 0; i < 3; i++)
          _systemMsg(
            id: 'add$page-$i',
            payload: {
              'type': 'member_joined',
              'actor': 'alice',
              'target': 'user$page-$i',
            },
            createdAt: 900000 - page * 86400 - i,
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier(
        additions(0),
        olderPages: [
          for (var page = 1; page <= 6; page++) additions(page),
          [
            _textMsg(
              id: 'old',
              pubkey: 'alice',
              content: 'Older chat',
              createdAt: 1000,
            ),
          ],
        ],
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 5);
      expect(findRichText('Older chat'), findsNothing);
      expect(find.text('Load earlier messages'), findsOneWidget);

      await tester.tap(find.text('Load earlier messages'));
      await tester.pumpAndSettle();

      expect(messagesNotifier.fetchOlderCalls, 7);
      expect(findRichText('Older chat'), findsOneWidget);
      expect(find.text('Load earlier messages'), findsNothing);
    });

    testWidgets('names no adder when several people added members', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _systemMsg(
              id: 'sys1',
              payload: {
                'type': 'member_joined',
                'actor': 'alice',
                'target': 'bob',
              },
              createdAt: 1000,
            ),
            _systemMsg(
              id: 'sys2',
              payload: {
                'type': 'member_joined',
                'actor': 'carol',
                'target': 'dave',
              },
              createdAt: 1060,
            ),
          ],
          users: {
            for (final name in ['alice', 'bob', 'carol', 'dave'])
              name: UserProfile(pubkey: name, displayName: name),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText(' were added to the conversation'), findsOneWidget);
      expect(find.text('bob'), findsOneWidget);
      expect(find.text('dave'), findsOneWidget);
      expect(find.text('alice'), findsNothing);
      expect(find.text('carol'), findsNothing);
    });

    testWidgets('aligns grouped reactions with the system message content', (
      tester,
    ) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'member_joined', 'actor': 'alice', 'target': 'bob'},
          createdAt: 1000,
        ),
        _systemMsg(
          id: 'sys2',
          payload: {
            'type': 'member_joined',
            'actor': 'alice',
            'target': 'carol',
          },
          createdAt: 1060,
        ),
        _reaction(id: 'reaction-1', targetId: 'sys1'),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
            'carol': const UserProfile(pubkey: 'carol', displayName: 'Carol'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final card = tester.getRect(
        find.byKey(const ValueKey('activity-card-sys1')),
      );
      expect(
        tester.getCenter(find.byType(ReactionRow)).dx,
        closeTo(card.center.dx, 0.01),
      );
    });

    testWidgets('a reacted message offers the + picker in the timeline', (
      tester,
    ) async {
      // Desktop puts the picker trigger beside existing reactions on every row,
      // so reacting doesn't require discovering the long-press sheet.
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(id: 'msg1', pubkey: 'alice', content: 'ship it'),
            _reaction(id: 'reaction-1', targetId: 'msg1'),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('combined-reaction-tray')),
        findsOneWidget,
      );
      await tester.tap(find.byKey(const ValueKey('combined-reaction-tray')));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('reaction-sheet-add')));
      // Not pumpAndSettle: with no dataset asset in a widget test the sheet
      // shows its loading spinner, which animates forever.
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 400));
      expect(find.byType(EmojiPickerSheet), findsOneWidget);
      expect(
        find.byKey(
          const ValueKey('reaction-details-sheet'),
          skipOffstage: false,
        ),
        findsNothing,
      );
    });

    testWidgets('an unreacted message keeps the timeline free of chrome', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [_textMsg(id: 'msg1', pubkey: 'alice', content: 'ship it')],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      // No reactions, no row — the + only trails reactions that already exist.
      expect(find.byKey(const ValueKey('add-reaction-pill')), findsNothing);
    });

    testWidgets('hides a voluntary leave', (tester) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'member_left', 'actor': 'bob'},
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob')},
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('system-message-row-sys1')),
        findsNothing,
      );
    });

    testWidgets('renders member_removed system event', (tester) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {
            'type': 'member_removed',
            'actor': 'alice',
            'target': 'bob',
          },
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Alice'), findsOneWidget);
      expect(findRichText('removed '), findsOneWidget);
      expect(
        find.byKey(const ValueKey('system-message-author-bob')),
        findsOneWidget,
      );
    });

    testWidgets('renders topic_changed system event', (tester) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {
            'type': 'topic_changed',
            'actor': 'alice',
            'topic': 'Release planning',
          },
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(
        findRichText('changed the topic to "Release planning"'),
        findsOneWidget,
      );
    });

    testWidgets('system message breaks author grouping', (tester) async {
      final messages = [
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'Before',
          createdAt: 1000,
        ),
        _systemMsg(
          id: 'sys1',
          payload: {
            'type': 'member_removed',
            'actor': 'bob',
            'target': 'carol',
          },
          createdAt: 1010,
        ),
        _textMsg(
          id: 'msg2',
          pubkey: 'alice',
          content: 'After',
          createdAt: 1020,
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      // Alice should appear twice — system message breaks grouping.
      expect(find.text('Alice'), findsNWidgets(2));
    });

    testWidgets('skips unknown system event types', (tester) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'unknown_future_type', 'actor': 'alice'},
        ),
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'Hello',
          createdAt: 1100,
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      // Only the text message should render, unknown system event is skipped.
      expect(findRichText('Hello'), findsOneWidget);
      // No system message row rendered for unknown type.
      expect(find.byIcon(BuzzIcons.arrowLeftRight), findsNothing);
    });
  });

  group('Deletions', () {
    testWidgets('deleted messages are not shown', (tester) async {
      final messages = [
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'Keep this',
          createdAt: 1000,
        ),
        _textMsg(
          id: 'msg2',
          pubkey: 'bob',
          content: 'Delete this',
          createdAt: 1100,
        ),
        _deletion(id: 'del1', targetIds: ['msg2'], createdAt: 1200),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText('Keep this'), findsOneWidget);
      expect(findRichText('Delete this'), findsNothing);
    });

    testWidgets('deletion of multiple messages', (tester) async {
      final messages = [
        _textMsg(id: 'msg1', pubkey: 'a', content: 'One', createdAt: 1000),
        _textMsg(id: 'msg2', pubkey: 'a', content: 'Two', createdAt: 1100),
        _textMsg(id: 'msg3', pubkey: 'a', content: 'Three', createdAt: 1200),
        _deletion(id: 'del1', targetIds: ['msg1', 'msg3'], createdAt: 1300),
      ];

      await tester.pumpWidget(_buildTestable(messages: messages));
      await tester.pumpAndSettle();

      expect(findRichText('One'), findsNothing);
      expect(findRichText('Two'), findsOneWidget);
      expect(findRichText('Three'), findsNothing);
    });
  });

  group('Edits', () {
    testWidgets('an identity link pill names the key it opens', (tester) async {
      // An edit carries no p tag, so the row resolves the keys its links
      // name: a label written into the link can't pass Mallory off as Wes,
      // and two edited namesakes keep their qualifiers.
      final wes = '1' * 64;
      final mallory = '2' * 64;
      final scoutA = '3' * 64;
      final scoutB = '4' * 64;
      final unknown = '5' * 64;
      final taggedUnknown = '6' * 64;
      String link(String label, String key) =>
          '[@$label](nostr:${fullNpub(key)})';
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: threadIdA,
              pubkey: 'alice',
              content: 'Draft',
              createdAt: 1000,
            ),
            _edit(
              id: 'linked-edit',
              targetId: threadIdA,
              content:
                  'ok ${link('Wes', mallory)} '
                  '${link('Scout', scoutA)} ${link('Scout', scoutB)} '
                  '${link('Previous', unknown)}',
              createdAt: 1100,
            ),
            // buzz-app writes a tagged mention as a link too.
            _textMsg(
              id: 'tagged-link',
              pubkey: 'alice',
              content: 'cc ${link('Tagged', taggedUnknown)}',
              createdAt: 1200,
              extraTags: [
                ['p', taggedUnknown],
              ],
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            wes: UserProfile(pubkey: wes, displayName: 'Wes'),
            mallory: UserProfile(pubkey: mallory, displayName: 'Mallory'),
            scoutA: UserProfile(pubkey: scoutA, displayName: 'Scout'),
            scoutB: UserProfile(pubkey: scoutB, displayName: 'Scout'),
          },
          members: [
            for (final key in ['alice', wes, scoutA, scoutB])
              ChannelMember(
                pubkey: key,
                role: 'member',
                joinedAt: DateTime(2025),
              ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      final pills = tester
          .widgetList<MessageMentionPill>(find.byType(MessageMentionPill))
          .map((pill) => pill.label)
          .toList();
      // The newest row, the tagged link, draws first.
      expect(pills, hasLength(5));
      expect(pills[1], 'Mallory');
      expect(pills.sublist(2, 4).toSet(), hasLength(2));
      expect(pills.sublist(2, 4), everyElement(startsWith('Scout ')));
      // A key with no name here, tagged or not, keeps the label written
      // into its link.
      expect([pills.first, pills.last], ['Tagged', 'Previous']);
    });

    testWidgets('an identity link pill catches up after restart and reconnect', (
      tester,
    ) async {
      // Review of #9841: an untagged link must not keep a restored former
      // name, must recover from an offline first lookup once the relay
      // reconnects, and must not ask again for a key that has no profile.
      final renamed = 'a' * 64;
      final offline = 'b' * 64;
      final nameless = 'c' * 64;
      String link(String label, String key) =>
          '[@$label](nostr:${fullNpub(key)})';
      final config = _LinkedProfileConfig();
      final storage = ProfileSnapshotStorage(_testPrefs);
      final me = pubkeyFromNsec(config.build().nsec)!;
      await storage.write(storage.capture(me, config.build().baseUrl), [
        (
          profile: UserProfile(pubkey: renamed, displayName: 'Old'),
          createdAt: 1,
          eventId: 'old',
        ),
      ]);
      addTearDown(() => storage.remove(me, config.build().baseUrl));
      final session = _LinkedProfileSession({renamed: 'New', offline: 'Back'})
        ..offline = true;
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'links',
              pubkey: 'alice',
              content:
                  'cc ${link('Renamed', renamed)} ${link('Written', offline)} '
                  '${link('Nobody', nameless)}',
              createdAt: 1000,
            ),
          ],
          relayConfigNotifier: config,
          relaySessionNotifier: session,
          userCacheNotifier: UserCacheNotifier(),
        ),
      );
      await tester.pumpAndSettle();
      List<String> labels() => tester
          .widgetList<MessageMentionPill>(find.byType(MessageMentionPill))
          .map((pill) => pill.label)
          .toList();
      // Offline: the restored name and the written labels.
      expect(labels(), ['Old', 'Written', 'Nobody']);
      expect(session.requested, containsAll([renamed, offline, nameless]));

      // The relay comes back: one retry resolves every link.
      session
        ..offline = false
        ..requested.clear()
        ..setConnectionStatus(SessionStatus.reconnecting);
      await tester.pump();
      session.setConnectionStatus(SessionStatus.connected);
      await tester.pumpAndSettle();
      expect(labels(), ['New', 'Back', 'Nobody']);
      expect(session.requested, unorderedEquals([renamed, offline, nameless]));

      // A key with no profile is not asked for again when a pill rebuilds
      // or remounts, while a key that failed would be.
      session.requested.clear();
      final cache = ProviderScope.containerOf(
        tester.element(find.byType(MessageMentionPill).first),
      ).read(userCacheProvider.notifier);
      expect(cache.needsLinkedLookup(nameless), isFalse);
      cache.requestLinked([nameless, renamed]);
      await tester.pumpAndSettle();
      expect(session.requested, isEmpty);
    });

    testWidgets('a row loads only the identity links it draws as pills', (
      tester,
    ) async {
      final drawn = '7' * 64;
      final quoted = '8' * 64;
      final commented = '9' * 64;
      String link(String key) => '[@Name](nostr:${fullNpub(key)})';
      final preloaded = <String>{};
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'links',
              pubkey: 'alice',
              content:
                  'see ${link(drawn)}\n\n> ~~~\n> ${link(quoted)}\n> ~~~\n\n'
                  '<!-- ${link(commented)} -->',
              createdAt: 1000,
            ),
          ],
          userCacheNotifier: _FakeUserCacheNotifier(
            const {},
            preload: (pubkeys) async {
              preloaded.addAll(pubkeys);
              return true;
            },
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(MessageMentionPill), findsOneWidget);
      expect(preloaded, contains(drawn));
      expect(preloaded, isNot(anyOf(contains(quoted), contains(commented))));
    });

    testWidgets('edited messages show updated content and (edited) label', (
      tester,
    ) async {
      final messages = [
        _textMsg(
          id: threadIdRoot,
          pubkey: 'alice',
          content: 'Original text',
          createdAt: 1000,
        ),
        // A grouped follow-up draws no author header, so the marker must
        // follow the body, not the header.
        _textMsg(
          id: threadIdMid,
          pubkey: 'alice',
          content: 'Draft',
          createdAt: 1010,
        ),
        _textMsg(
          id: 'msg3',
          pubkey: 'alice',
          content: 'Plain',
          createdAt: 1020,
        ),
        _edit(
          id: 'edit1',
          targetId: threadIdRoot,
          content: 'Edited text',
          createdAt: 1100,
        ),
        _edit(
          id: 'edit2',
          targetId: threadIdMid,
          content: 'Final',
          createdAt: 1110,
        ),
        _textMsg(
          id: threadIdR1,
          pubkey: 'bob',
          content: 'Typo',
          createdAt: 1030,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
        _edit(
          id: 'edit3',
          pubkey: 'bob',
          targetId: threadIdR1,
          content: 'Fixed',
          createdAt: 1120,
        ),
      ];
      final clipboardTexts = <String>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(SystemChannels.platform, (call) async {
            if (call.method == 'Clipboard.setData') {
              clipboardTexts.add((call.arguments as Map)['text'] as String);
            }
            return null;
          });
      addTearDown(
        () => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(SystemChannels.platform, null),
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText('Edited text (edited)'), findsOneWidget);
      expect(findRichText('Original text'), findsNothing);
      expect(findRichText('Final (edited)'), findsOneWidget);
      expect(findRichText('Plain'), findsOneWidget);
      expect(findRichText('Plain (edited)'), findsNothing);

      // Copy takes the edited text, never the marker.
      await tester.longPress(findRichText('Edited text (edited)'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Copy text'));
      await tester.pumpAndSettle();
      expect(clipboardTexts, ['Edited text']);

      // The thread marks its edited head and its edited reply.
      await tester.tap(
        find.byKey(const ValueKey('thread-summary-$threadIdRoot')),
      );
      await tester.pumpAndSettle();
      expect(find.byType(ThreadDetailPage), findsOneWidget);
      final thread = find.byType(ThreadDetailPage);
      for (final text in ['Edited text (edited)', 'Fixed (edited)']) {
        expect(
          find.descendant(of: thread, matching: findRichText(text)),
          findsOneWidget,
          reason: text,
        );
      }
    });

    testWidgets('latest edit wins when multiple edits exist', (tester) async {
      final messages = [
        _textMsg(
          id: threadIdA,
          pubkey: 'alice',
          content: 'V1',
          createdAt: 1000,
        ),
        _edit(id: 'e1', targetId: threadIdA, content: 'V2', createdAt: 1100),
        _edit(id: 'e2', targetId: threadIdA, content: 'V3', createdAt: 1200),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(findRichText('V3'), findsOneWidget);
      expect(findRichText('V1'), findsNothing);
      expect(findRichText('V2'), findsNothing);
    });
  });

  for (final visibility in ['open', 'private']) {
    testWidgets(
      'ordinary $visibility send survives a Solo offline-cache failure',
      (tester) async {
        final sender = _RecordingOrdinarySender();
        final channel = Channel(
          id: _channelId,
          name: 'Ordinary',
          channelType: 'stream',
          visibility: visibility,
          description: '',
          createdBy: 'self',
          createdAt: DateTime(2026),
          memberCount: 2,
          isMember: true,
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [],
            disableRetries: true,
            sender: sender,
            organization: Stream.error(const MeCacheException()),
            home: ChannelDetailPage(channel: channel),
          ),
        );
        await tester.pumpAndSettle();
        await tester
            .widget<ComposeBar>(find.byType(ComposeBar))
            .onSend('Still usable', []);
        expect(sender.sent, ['Still usable']);
      },
    );
  }

  testWidgets(
    'affirmative ordinary route sends without waiting for Solo lookup',
    (tester) async {
      final sender = _RecordingOrdinarySender();
      final pending = StreamController<MeGroups>();
      addTearDown(pending.close);
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          sender: sender,
          organization: pending.stream,
          home: ChannelDetailPage(
            channel: _testChannel,
            placement: ChannelRoutePlacement.ordinary,
          ),
        ),
      );
      await tester.pump();
      expect(find.byType(ComposeBar), findsOneWidget);
      await tester
          .widget<ComposeBar>(find.byType(ComposeBar))
          .onSend('Immediate', []);
      expect(sender.sent, ['Immediate']);
      await tester.pumpWidget(const SizedBox());
      await tester.pump(const Duration(seconds: 3));
    },
  );

  testWidgets('a thread reply in a DM opened ahead of the list addresses it', (
    tester,
  ) async {
    final sender = _RecordingOrdinarySender();
    final dm = Channel(
      id: _channelId,
      name: 'Pat',
      channelType: 'dm',
      visibility: 'private',
      description: '',
      createdBy: 'self',
      createdAt: DateTime(2026),
      memberCount: 2,
      isMember: true,
      participantPubkeys: const ['self', 'pat'],
    );
    final head = formatTimeline([
      _textMsg(id: threadIdThreadDashRoot, pubkey: 'pat', content: 'Hi'),
    ]).single;
    final channels = _FakeChannelsNotifier(const []);
    await tester.pumpWidget(
      _buildTestable(
        messages: [],
        sender: sender,
        channelsNotifier: channels,
        home: ThreadDetailPage(
          threadHead: head,
          allMessages: [head],
          channelId: _channelId,
          currentPubkey: 'self',
          isMember: true,
          isArchived: false,
        ),
      ),
    );
    // The DM was just opened, so the reloading list does not have it yet.
    channels.rememberOpened(dm);
    await tester.pumpAndSettle();
    await tester
        .widget<ComposeBar>(find.byType(ComposeBar))
        .onSend('Reply', []);
    expect(sender.sent, ['Reply']);
    expect(sender.channels.single?.isDm, isTrue);
  });

  testWidgets('affirmative Solo route never falls back to ordinary sending', (
    tester,
  ) async {
    final sender = _RecordingOrdinarySender();
    await tester.pumpWidget(
      _buildTestable(
        messages: [],
        personalChat: true,
        disableRetries: true,
        sender: sender,
        organization: Stream.error(const MeCacheException()),
        home: ChannelDetailPage(
          channel: _testChannel,
          personalChat: true,
          placement: ChannelRoutePlacement.ordinary,
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(find.byKey(const ValueKey('me-chat-settings-button')), findsNothing);
    await expectLater(
      tester
          .widget<ComposeBar>(find.byType(ComposeBar))
          .onSend('Must not leak', []),
      throwsStateError,
    );
    expect(sender.sent, isEmpty);
  });

  for (final own in [true, false]) {
    testWidgets('Solo inventory preserves owner-aware sending: $own', (
      tester,
    ) async {
      final ordinary = _RecordingOrdinarySender(),
          solo = _RecordingOrdinarySender();
      final channel = Channel(
        id: _channelId,
        name: 'Labeled Solo',
        channelType: 'stream',
        visibility: 'private',
        labels: const ['buzz.solo'],
        description: '',
        createdBy: own ? 'self' : 'other',
        createdAt: DateTime(2026),
        memberCount: 2,
        isMember: true,
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          channel: channel,
          signingPubkey: 'self',
          bestie: 'agent',
          personalChat: true,
          organization: Stream.value(const MeGroups(channels: [_channelId])),
          sender: ordinary,
          soloSender: solo,
          members: [
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2026),
            ),
          ],
          home: own ? ChannelDetailPage(channel: channel) : const MePage(),
        ),
      );
      await tester.pumpAndSettle();
      if (!own) {
        await tester.tap(find.text('Labeled Solo'));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('me-chat-settings-button')),
          findsNothing,
        );
      }
      await tester
          .widget<ComposeBar>(find.byType(ComposeBar))
          .onSend('Label message', own ? ['agent'] : []);
      expect(own ? solo.sent : ordinary.sent, ['Label message']);
      expect(own ? ordinary.sent : solo.sent, isEmpty);
    });
  }

  testWidgets(
    'foreign Solo cannot force the personal sender through a route hint',
    (tester) async {
      final ordinary = _RecordingOrdinarySender(),
          solo = _RecordingOrdinarySender();
      final channel = Channel(
        id: _channelId,
        name: 'Shared Solo',
        channelType: 'stream',
        visibility: 'private',
        labels: const ['buzz.solo'],
        description: '',
        createdBy: 'other',
        createdAt: DateTime(2026),
        memberCount: 2,
        isMember: true,
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          channel: channel,
          signingPubkey: 'self',
          personalChat: true,
          organization: Stream.value(const MeGroups(channels: [_channelId])),
          sender: ordinary,
          soloSender: solo,
          members: [
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2026),
            ),
          ],
          home: ChannelDetailPage(channel: channel, personalChat: true),
        ),
      );
      await tester.pumpAndSettle();
      await expectLater(
        tester.widget<ComposeBar>(find.byType(ComposeBar)).onSend('Rejected', [
          'agent',
        ]),
        throwsA(
          isA<StateError>().having(
            (e) => e.message,
            'message',
            'Refresh Solo before sending to this chat.',
          ),
        ),
      );
      expect(solo.sent, isEmpty);
      expect(ordinary.sent, isEmpty);
    },
  );

  testWidgets(
    'identified Solo sends explicit people and agents from the composer',
    (tester) async {
      final ordinary = _RecordingOrdinarySender(),
          solo = _RecordingOrdinarySender();
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          personalChat: true,
          sender: ordinary,
          soloSender: solo,
          users: const {
            'person': UserProfile(pubkey: 'person', displayName: 'Alice'),
            'agent': UserProfile(pubkey: 'agent', displayName: 'Helper'),
          },
          members: [
            ChannelMember(
              pubkey: 'agent',
              role: 'bot',
              joinedAt: DateTime(2026),
            ),
            ChannelMember(
              pubkey: 'person',
              role: 'member',
              joinedAt: DateTime(2026),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.descendant(
          of: find.byType(ComposeBar),
          matching: find.text('Message'),
        ),
      );
      await tester.pumpAndSettle();
      final editor = find.descendant(
        of: find.byType(ComposeBar),
        matching: find.byType(TextField),
      );
      for (final draft in [
        '@Alice Hello',
        '@Alice @Helper Together',
        '@Helper Work',
      ]) {
        await tester.enterText(editor, draft);
        await tester.pumpAndSettle();
        if (defaultTargetPlatform == TargetPlatform.iOS) {
          tester
              .widget<IosGlassNavigationButton>(
                find.byWidgetPredicate(
                  (widget) =>
                      widget is IosGlassNavigationButton &&
                      widget.semanticLabel == 'Send',
                ),
              )
              .onPressed!();
        } else {
          await tester.tap(find.byTooltip('Send'));
        }
        await tester.pumpAndSettle();
        expect(tester.widget<TextField>(editor).controller!.text, isEmpty);
        expect(find.text('Not sent. Community changed.'), findsNothing);
      }
      expect(solo.sent, [
        '@Alice Hello',
        '@Alice @Helper Together',
        '@Helper Work',
      ]);
      expect(solo.recipients, [
        ['person'],
        ['person', 'agent'],
        ['agent'],
      ]);
      expect(ordinary.sent, isEmpty);
    },
    variant: TargetPlatformVariant({
      TargetPlatform.iOS,
      TargetPlatform.android,
    }),
  );

  testWidgets('unknown Solo placement remains readable but cannot send', (
    tester,
  ) async {
    await tester.pumpWidget(
      _buildTestable(
        disableRetries: true,
        placement: ChannelRoutePlacement.unresolved,
        organization: Stream.error(StateError('offline')),
        channel: Channel(
          id: _channelId,
          name: 'Unresolved private chat',
          channelType: 'stream',
          visibility: 'private',
          description: '',
          createdBy: 'self',
          createdAt: DateTime(2026),
          memberCount: 2,
          isMember: true,
        ),
        messages: [
          _textMsg(id: 'visible', pubkey: 'alice', content: 'Cached message'),
        ],
      ),
    );
    await tester.pumpAndSettle();
    expect(findRichText('Cached message'), findsOneWidget);
    final compose = tester.widget<ComposeBar>(find.byType(ComposeBar));
    await expectLater(
      compose.onSend('Do not route without placement', []),
      throwsStateError,
    );
  });

  testWidgets(
    'default Activity/deep-link entry resolves Solo and keeps replies inline',
    (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          personalChat: true,
          messages: [
            _textMsg(id: threadIdRoot, pubkey: 'self', content: 'Question'),
            _textMsg(
              id: threadIdReplyZero,
              pubkey: 'alice',
              content: 'Agent answer',
              extraTags: [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
          ],
          home: ChannelDetailPage(
            channel: Channel(
              id: _channelId,
              name: 'Solo chat',
              channelType: 'stream',
              visibility: 'private',
              description: '',
              createdBy: 'self',
              createdAt: DateTime(2026),
              memberCount: 2,
              isMember: true,
            ),
            initialMessageId: threadIdReplyZero,
            initialThreadRootId: threadIdRoot,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('me-chat-settings-button')),
        findsNothing,
      );
      expect(findRichText('Agent answer'), findsOneWidget);
      expect(find.byType(ThreadDetailPage), findsNothing);
      final container = ProviderScope.containerOf(
        tester.element(find.byType(ChannelDetailPage)),
      );
      final notifier =
          container.read(meMessagesProvider(_channelId).notifier)
              as _FakeMessagesNotifier;
      expect(notifier.loadedEventIds, contains(threadIdReplyZero));
    },
  );

  group('Typing indicator', () {
    testWidgets('Me reply consumes typing and grows its pending bubble', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final prompt = _textMsg(
        id: threadIdRoot,
        pubkey: 'self',
        content: 'Hello',
        createdAt: now - 3,
      );
      final typing = _FakeTypingNotifier(const []);
      await tester.pumpWidget(
        _buildTestable(
          personalChat: true,
          messages: [prompt],
          typingNotifier: typing,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();
      typing.setEntries([
        TypingEntry(
          pubkey: 'alice',
          threadHeadId: threadIdRoot,
          expiresAtMs: (now - 1) * 1000 + 8000,
        ),
      ]);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 250));
      expect(find.byKey(const ValueKey('agent-typing-bubble')), findsOneWidget);
      final container = ProviderScope.containerOf(
        tester.element(find.byType(ChannelDetailPage)),
      );
      final messages =
          container.read(meMessagesProvider(_channelId).notifier)
              as _FakeMessagesNotifier;
      messages.setMessages([
        prompt,
        _textMsg(
          id: 'reply',
          pubkey: 'alice',
          content: 'Here is the reply',
          createdAt: now,
          extraTags: [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      ]);
      await tester.pump();
      expect(
        find.byKey(const ValueKey('inline-agent-typing-alice')),
        findsNothing,
      );
      final handoff = tester.widget<AgentReplyHandoff>(
        find.byKey(const ValueKey('reply-handoff-reply')),
      );
      expect(handoff.animate, isTrue);
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('agent-typing-bubble')), findsNothing);
      expect(findRichText('Here is the reply'), findsOneWidget);
    });

    for (final scenario in [
      (personal: true, dm: false, agent: true, group: false, visible: true),
      (personal: false, dm: false, agent: true, group: false, visible: false),
      (personal: false, dm: true, agent: true, group: false, visible: false),
      (personal: false, dm: true, agent: false, group: false, visible: false),
      (personal: false, dm: true, agent: true, group: true, visible: false),
    ]) {
      testWidgets('reply-scoped typing follows conversation scope: $scenario', (
        tester,
      ) async {
        final typing = _FakeTypingNotifier(const []);
        await tester.pumpWidget(
          _buildTestable(
            personalChat: scenario.personal,
            knownAgentPubkeys: scenario.agent ? {'alice'} : <String>{},
            channel: scenario.dm
                ? Channel(
                    id: _channelId,
                    name: 'DM',
                    channelType: 'dm',
                    visibility: 'private',
                    description: '',
                    createdBy: 'self',
                    createdAt: DateTime(2025),
                    memberCount: scenario.group ? 3 : 2,
                    participantPubkeys: [
                      'self',
                      'alice',
                      if (scenario.group) 'bob',
                    ],
                    isMember: true,
                  )
                : null,
            messages: [
              _textMsg(id: 'prompt', pubkey: 'self', content: 'Hello'),
            ],
            typingNotifier: typing,
            disableAnimations: true,
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
          ),
        );
        await tester.pumpAndSettle();
        typing.setEntries(const [
          TypingEntry(
            pubkey: 'alice',
            threadHeadId: 'prompt',
            expiresAtMs: 9999999999999,
          ),
        ]);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('inline-agent-typing-alice')),
          scenario.visible ? findsOneWidget : findsNothing,
        );
        expect(find.text('Alice is typing…'), findsNothing);
        if (scenario.dm && scenario.agent) {
          expect(
            find.byKey(const ValueKey('thread-working-dots')),
            findsOneWidget,
          );
          final bubble = find.byWidgetPredicate(
            (widget) => widget is MessageContent && widget.content == 'Hello',
          );
          expect(
            tester
                .getRect(find.byKey(const ValueKey('thread-working-container')))
                .right,
            closeTo(tester.getRect(bubble).right - 32, 0.1),
          );
        }
        typing.setEntries(const []);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('inline-agent-typing-alice')),
          findsNothing,
        );
      });
    }

    testWidgets('an agent working in a thread shows on its root message', (
      tester,
    ) async {
      final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
      final prompt = _textMsg(
        id: threadIdRoot,
        pubkey: 'self',
        content: 'morty say hi',
        createdAt: now - 3,
      );
      final typing = _FakeTypingNotifier(const []);
      final inventory = {'morty', 'summer', 'jerry'};
      await tester.pumpWidget(
        _buildTestable(
          messages: [prompt],
          typingNotifier: typing,
          disableAnimations: true,
          huddleCurrentPubkey: 'self',
          knownAgentPubkeys: const {'rick'},
          inventoryAgents: inventory,
          users: const {
            'morty': UserProfile(pubkey: 'morty', displayName: 'Morty'),
            'summer': UserProfile(pubkey: 'summer', displayName: 'Summer'),
            'jerry': UserProfile(pubkey: 'jerry', displayName: 'Jerry'),
            // An owner attestation alone is not desktop's inventory.
            'rick': UserProfile(
              pubkey: 'rick',
              displayName: 'Rick',
              ownerPubkey: 'self',
            ),
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();
      final row = find.byKey(ValueKey('thread-summary-$threadIdRoot'));
      List<String> rowAvatars() => [
        for (final avatar in tester.widgetList<SmallAvatar>(
          find.descendant(of: row, matching: find.byType(SmallAvatar)),
        ))
          avatar.pubkey,
      ];
      final connector = find.descendant(
        of: row,
        matching: find.byWidgetPredicate(
          (widget) =>
              widget is CustomPaint &&
              widget.painter.runtimeType.toString() == '_ReplyConnector',
        ),
      );
      // The channel's typing row, by its line of the spoken status. The
      // newest timeline item merges its day label into the same node.
      Finder typingRow(String label) => find.bySemanticsLabel(
        RegExp('^${RegExp.escape(label)}\$', multiLine: true),
      );
      expect(row, findsNothing);

      // As on desktop, people and agents outside the user's inventory typing
      // in the thread stay inside the thread view.
      typing.setEntries([
        for (final pubkey in ['alice', 'rick'])
          TypingEntry(
            pubkey: pubkey,
            threadHeadId: threadIdRoot,
            expiresAtMs: (now + 8) * 1000,
          ),
      ]);
      await tester.pumpAndSettle();
      expect(row, findsNothing);
      expect(find.byKey(const ValueKey('agent-typing-bubble')), findsNothing);

      // As on desktop, at most two working avatars show, then a count.
      typing.setEntries([
        for (final pubkey in ['morty', 'summer', 'jerry', 'rick'])
          TypingEntry(
            pubkey: pubkey,
            threadHeadId: threadIdRoot,
            expiresAtMs: (now + 8) * 1000,
          ),
      ]);
      await tester.pumpAndSettle();
      expect(
        find.bySemanticsLabel('View thread: 3 agents are working'),
        findsOneWidget,
      );
      // As on desktop, the channel's typing row shows them too.
      expect(typingRow('Morty and 2 others are typing'), findsOneWidget);
      expect(rowAvatars(), ['morty', 'summer']);
      // Working avatars use the agent shape, though no profile names an owner.
      for (final avatar
          in find
              .descendant(of: row, matching: find.byType(SmallAvatar))
              .evaluate()) {
        final frame = tester.widget<Container>(
          find
              .descendant(
                of: find.byWidget(avatar.widget),
                matching: find.byType(Container),
              )
              .first,
        );
        final shape = (frame.decoration! as ShapeDecoration).shape;
        expect(
          shape,
          avatarShape(isAgent: true, side: (shape as OutlinedBorder).side),
        );
      }
      // Working activity already belongs to the thread.
      expect(connector, findsOneWidget);
      expect(
        find.descendant(of: row, matching: find.text('+1')),
        findsOneWidget,
      );
      expect(
        find.descendant(of: row, matching: find.text('View thread')),
        findsNothing,
      );

      typing.setEntries([
        TypingEntry(
          pubkey: 'morty',
          threadHeadId: threadIdRoot,
          expiresAtMs: (now + 8) * 1000,
        ),
      ]);
      await tester.pumpAndSettle();
      expect(row, findsOneWidget);
      expect(
        find.descendant(
          of: row,
          matching: find.byKey(const ValueKey('thread-working-dots')),
        ),
        findsOneWidget,
      );
      expect(typingRow('Morty is typing'), findsOneWidget);
      expect(
        tester
            .widget<AvatarImage>(
              find.byKey(const ValueKey('inline-agent-typing-morty')),
            )
            .isAgent,
        isTrue,
      );
      expect(
        find.bySemanticsLabel('View thread: Morty is working'),
        findsOneWidget,
      );

      // The row opens the thread before its first reply.
      await tester.tap(row);
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<ThreadDetailPage>(find.byType(ThreadDetailPage))
            .threadHead
            .id,
        threadIdRoot,
      );
      // The opened thread shares the inline group, even before its first reply.
      expect(
        find.byKey(const ValueKey('typing-avatar-cluster')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('channel-typing-indicator')),
        findsNothing,
      );
      expect(find.byKey(const ValueKey('conversation-activity')), findsNothing);
      expect(find.text('Morty is typing…'), findsNothing);
      expect(
        tester
            .widget<AvatarImage>(
              find.byKey(const ValueKey('inline-agent-typing-morty')),
            )
            .isAgent,
        isTrue,
      );
      await tester.pageBack();
      await tester.pumpAndSettle();

      final container = ProviderScope.containerOf(
        tester.element(find.byType(ChannelDetailPage)),
      );
      final messages =
          container.read(channelMessagesProvider(_channelId).notifier)
              as _FakeMessagesNotifier;
      messages.setMessages([
        prompt,
        _textMsg(
          id: 'reply',
          pubkey: 'morty',
          content: 'hi',
          createdAt: now,
          extraTags: [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      ]);
      await tester.pumpAndSettle();
      expect(
        find.bySemanticsLabel('View thread: 1 reply. Morty working'),
        findsOneWidget,
      );
      // The reply ends Morty's pending bubble in the channel.
      expect(typingRow('Morty is typing'), findsNothing);
      // Morty shows once, in the working group, not also as a participant.
      expect(rowAvatars(), ['morty']);
      expect(connector, findsOneWidget);

      typing.setEntries(const []);
      await tester.pumpAndSettle();
      expect(row, findsOneWidget);
      expect(find.byKey(const ValueKey('thread-working-dots')), findsNothing);
      expect(find.bySemanticsLabel('View thread: 1 reply'), findsOneWidget);

      // While Summer keeps typing, the inventory is still read again, so
      // Morty stops counting once removed from it.
      inventory.remove('morty');
      typing.setEntries([
        for (final pubkey in ['summer', 'morty'])
          TypingEntry(
            pubkey: pubkey,
            threadHeadId: threadIdRoot,
            expiresAtMs: (now + 60) * 1000,
          ),
      ]);
      await tester.pumpAndSettle();
      await tester.pump(meAgentInventoryMaxAge);
      await tester.pumpAndSettle();
      expect(
        find.bySemanticsLabel('View thread: 1 reply. Summer working'),
        findsOneWidget,
      );
      expect(typingRow('Summer is typing'), findsOneWidget);

      // With replies present, mixed human/agent typing shares one group after
      // the last reply, and Back returns to the working reply link.
      typing.setEntries([
        for (final pubkey in ['summer', 'alice'])
          TypingEntry(
            pubkey: pubkey,
            threadHeadId: threadIdRoot,
            expiresAtMs: (now + 120) * 1000,
          ),
      ]);
      await tester.pumpAndSettle();
      await tester.tap(row);
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('typing-avatar-cluster')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('inline-agent-typing-alice')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('inline-agent-typing-summer')),
        findsOneWidget,
      );
      expect(
        tester
            .getTopLeft(find.byKey(const ValueKey('typing-avatar-cluster')))
            .dy,
        greaterThan(
          tester
              .getBottomLeft(
                find.descendant(
                  of: find.byKey(const ValueKey('thread-message-group-reply')),
                  matching: findRichText('hi'),
                ),
              )
              .dy,
        ),
      );
      typing.setEntries(const []);
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('typing-avatar-cluster')), findsNothing);
      await tester.pageBack();
      await tester.pumpAndSettle();
      expect(find.bySemanticsLabel('View thread: 1 reply'), findsOneWidget);
    });

    testWidgets('shows single typer', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          typing: [
            TypingEntry(
              pubkey: 'alice',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(
        find.byKey(const ValueKey('inline-agent-typing-alice')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('agent-typing-dot-2')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('channel-typing-indicator')),
        findsNothing,
      );
    });

    testWidgets('shows two typers', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          typing: [
            TypingEntry(
              pubkey: 'alice',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
            TypingEntry(
              pubkey: 'bob',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(find.byKey(const ValueKey('agent-typing-dot-2')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('inline-agent-typing-alice')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('inline-agent-typing-bob')),
        findsOneWidget,
      );
    });

    testWidgets('shares one bubble among three typers', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          typing: [
            TypingEntry(
              pubkey: 'alice',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
            TypingEntry(
              pubkey: 'bob',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
            TypingEntry(
              pubkey: 'carol',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
            'carol': const UserProfile(pubkey: 'carol', displayName: 'Carol'),
          },
        ),
      );
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));

      expect(find.byKey(const ValueKey('agent-typing-dot-2')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('inline-agent-typing-alice')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('inline-agent-typing-bob')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('inline-agent-typing-carol')),
        findsOneWidget,
      );
    });

    testWidgets('keeps inline dots static when motion is reduced', (
      tester,
    ) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [],
          typing: [
            TypingEntry(
              pubkey: 'alice',
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 8000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          disableAnimations: true,
        ),
      );
      await tester.pump();
      await tester.pump();

      expect(find.byKey(const ValueKey('agent-typing-dot-2')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('channel-typing-shimmer')),
        findsNothing,
      );
    });
  });

  group('Compose bar', () {
    testWidgets('expands from the channel hint into the composer controls', (
      tester,
    ) async {
      await tester.pumpWidget(_buildTestable(messages: []));
      await tester.pumpAndSettle();

      expect(find.byType(TextField), findsNothing);
      expect(find.byTooltip('Emoji').hitTestable(), findsOneWidget);

      await tester.tap(find.text('Message'));
      await tester.pumpAndSettle();

      expect(find.byType(TextField), findsOneWidget);
      expect(find.byTooltip('Emoji').hitTestable(), findsOneWidget);
    });

    testWidgets('shows hint text', (tester) async {
      await tester.pumpWidget(_buildTestable(messages: []));
      await tester.pumpAndSettle();

      expect(find.text('Message'), findsOneWidget);
    });
  });

  group('App bar', () {
    testWidgets('aligns the Channel Details iOS back control with channels', (
      tester,
    ) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          home: Builder(
            builder: (context) => Scaffold(
              body: TextButton(
                onPressed: () => Navigator.of(context).push(
                  MaterialPageRoute<void>(
                    builder: (_) => ChannelDetailPage(channel: _testChannel),
                  ),
                ),
                child: const Text('Open channel'),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Open channel'));
      await tester.pumpAndSettle();

      final channelView = tester.widget<UiKitView>(
        find.byWidgetPredicate(
          (widget) =>
              widget is UiKitView &&
              widget.viewType == 'buzz/ios_navigation_bar',
        ),
      );
      expect(channelView.viewType, 'buzz/ios_navigation_bar');
      expect(channelView.creationParams, containsPair('back', true));
      unawaited(
        showChannelDetailsPage(
          context: tester.element(find.byType(ChannelDetailPage)),
          channel: _testChannel,
          currentPubkey: null,
          onMemberTap: (_, _) {},
        ),
      );
      await tester.pumpAndSettle();
      final detailsView = tester.widget<UiKitView>(
        find.byWidgetPredicate(
          (widget) =>
              widget is UiKitView &&
              widget.viewType == 'buzz/ios_navigation_bar',
        ),
      );
      expect(detailsView.viewType, 'buzz/ios_navigation_bar');
      expect(
        (detailsView.creationParams! as Map)['leading'],
        containsPair('symbol', 'chevron.backward'),
      );
      debugDefaultTargetPlatformOverride = null;
      expect(tester.takeException(), isNull);
    });

    testWidgets('matches the channel header placement on iOS', (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      const nativeChannel = MethodChannel('buzz/ios_navigation_bar/43');
      tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        nativeChannel,
        (_) async => null,
      );
      addTearDown(
        () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          nativeChannel,
          null,
        ),
      );

      final root = _textMsg(
        id: 'thread-header-root',
        pubkey: 'alice',
        content: 'Thread root',
      );
      final timelineMessages = formatTimeline([root]);

      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          textScaler: const TextScaler.linear(2),
          home: Builder(
            builder: (context) => Scaffold(
              body: TextButton(
                onPressed: () => Navigator.of(context).push(
                  MaterialPageRoute<void>(
                    builder: (_) => ThreadDetailPage(
                      threadHead: timelineMessages.single,
                      allMessages: timelineMessages,
                      channelId: _testChannel.id,
                      currentPubkey: null,
                      isMember: true,
                      isArchived: false,
                    ),
                  ),
                ),
                child: const Text('Open thread'),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Open thread'));
      await tester.pumpAndSettle();

      final nativeView = tester.widget<UiKitView>(
        find.byWidgetPredicate(
          (widget) =>
              widget is UiKitView &&
              widget.viewType == 'buzz/ios_navigation_bar',
        ),
      );
      expect(nativeView.viewType, 'buzz/ios_navigation_bar');
      expect(nativeView.creationParams, containsPair('title', 'Thread'));
      expect(
        (nativeView.creationParams! as Map)['leading'],
        containsPair('symbol', 'chevron.backward'),
      );
      expect(tester.takeException(), isNull);

      nativeView.onPlatformViewCreated!(43);
      await tester.pump();
      await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
        nativeChannel.name,
        nativeChannel.codec.encodeMethodCall(
          const MethodCall('action', 'leading'),
        ),
        (_) {},
      );
      await tester.pumpAndSettle();

      expect(find.byType(ThreadDetailPage), findsNothing);
      expect(find.text('Open thread'), findsOneWidget);
      debugDefaultTargetPlatformOverride = null;
    });

    testWidgets('native DM header keeps live names above a name-only capsule', (
      tester,
    ) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      final relay = PresenceTestRelay();
      final dm = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: '',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 2,
        participants: const ['Self', 'Alice'],
        participantPubkeys: const ['self', 'alice'],
        isMember: true,
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dm,
          relaySessionNotifier: relay,
        ),
      );
      await tester.pumpAndSettle();
      final finder = find.byWidgetPredicate(
        (w) => w is UiKitView && w.viewType == 'buzz/ios_navigation_bar',
      );
      final view = tester.widget<UiKitView>(finder);
      Map<Object?, Object?> payload = view.creationParams! as Map;
      expect(payload['subtitle'], '');
      expect(payload['titlePresenceColor'], isNull);
      expect(payload['titleEnabled'], isTrue);
      expect(
        (payload['actions'] as List).where(
          (action) => (action as Map)['symbol'] == 'ellipsis',
        ),
        isEmpty,
      );
      expect(payload['titleAvatar'], isNull);
      const channel = MethodChannel('buzz/ios_navigation_bar/197');
      tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(channel, (
        call,
      ) async {
        if (call.method == 'configure') payload = call.arguments as Map;
        return null;
      });
      addTearDown(
        () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          channel,
          null,
        ),
      );
      view.onPlatformViewCreated!(197);
      await tester.pump();
      final container = ProviderScope.containerOf(
        tester.element(find.byType(ChannelDetailPage)),
      );
      final users =
          container.read(userCacheProvider.notifier) as _FakeUserCacheNotifier;
      users.replace(
        const UserProfile(
          pubkey: 'alice',
          displayName: 'Alicia',
          avatarUrl: 'https://example.com/alicia.png',
        ),
      );
      await tester.pumpAndSettle();
      expect(payload['title'], 'Alicia');
      expect(payload['titleAvatar'], isNull);
      expect(payload['subtitle'], '');
      expect(payload['titlePresenceColor'], isNull);
      users.replace(const UserProfile(pubkey: 'alice', displayName: 'Bob'));
      await tester.pumpAndSettle();
      expect(payload['title'], 'Bob');
      expect(payload['titleAvatar'], isNull);

      await tester.pumpWidget(const SizedBox());
      debugDefaultTargetPlatformOverride = null;
    });

    testWidgets('native DM title disambiguates live participant namesakes', (
      tester,
    ) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      const alice =
          'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
      const bob =
          'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
      final users = _FakeUserCacheNotifier(const {
        alice: UserProfile(pubkey: alice, displayName: 'Alice'),
        bob: UserProfile(pubkey: bob, displayName: 'Bob'),
      });
      final dm = Channel(
        id: _channelId,
        name: 'DM',
        channelType: 'dm',
        visibility: 'private',
        description: '',
        createdBy: 'self',
        createdAt: DateTime(2025),
        memberCount: 3,
        participants: const ['Self', 'Alice', 'Bob'],
        participantPubkeys: const ['self', alice, bob],
        isMember: true,
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          channel: dm,
          userCacheNotifier: users,
        ),
      );
      await tester.pumpAndSettle();
      Map payload() =>
          tester
                  .widget<UiKitView>(
                    find.byWidgetPredicate(
                      (w) =>
                          w is UiKitView &&
                          w.viewType == 'buzz/ios_navigation_bar',
                    ),
                  )
                  .creationParams!
              as Map;
      expect(payload()['title'], 'Alice, Bob');
      expect(
        payload()['titleMaxWidth'],
        closeTo(
          tester.getSize(find.byKey(const ValueKey('composer-surface'))).width *
              2 /
              3,
          0.5,
        ),
      );

      users.replace(const UserProfile(pubkey: bob, displayName: 'Alice'));
      await tester.pumpAndSettle();
      final title = payload()['title'] as String;
      expect(title, isNot('Alice'));
      expect('Alice'.allMatches(title), hasLength(2));
      expect(title, contains(', '));
      await tester.pumpWidget(const SizedBox());
      debugDefaultTargetPlatformOverride = null;
    });

    for (final dm in [false, true]) {
      testWidgets('native temporary title updates retention text dm=$dm', (
        tester,
      ) async {
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);
        Channel conversation({int? ttlSeconds, DateTime? deadline}) => Channel(
          id: _channelId,
          name: dm ? 'DM' : 'general',
          channelType: dm ? 'dm' : 'channel',
          visibility: 'private',
          description: '',
          createdBy: 'self',
          createdAt: DateTime(2025),
          memberCount: 2,
          participants: const ['Self', 'Alice'],
          participantPubkeys: const ['self', 'alice'],
          isMember: true,
          ttlSeconds: ttlSeconds,
          ttlDeadline: deadline,
        );
        final initial = conversation(ttlSeconds: 3600);
        var current = initial;
        final channels = _FakeChannelsNotifier([initial]);
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            channel: initial,
            channelsNotifier: channels,
            channelDetails: () => ChannelDetails.fromChannel(current),
          ),
        );
        await tester.pumpAndSettle();
        final view = tester.widget<UiKitView>(
          find.byWidgetPredicate(
            (w) => w is UiKitView && w.viewType == 'buzz/ios_navigation_bar',
          ),
        );
        Map payload = view.creationParams! as Map;
        expect(
          payload['ephemeralLabel'],
          contains('after 1 hour of inactivity'),
        );
        expect(payload['subtitle'], isEmpty);
        const bridge = MethodChannel('buzz/ios_navigation_bar/297');
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(bridge, (
          call,
        ) async {
          if (call.method == 'configure') payload = call.arguments as Map;
          return null;
        });
        addTearDown(
          () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            bridge,
            null,
          ),
        );
        view.onPlatformViewCreated!(297);
        await tester.pump();
        current = conversation(deadline: DateTime(2020));
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ChannelDetailPage)),
        );
        container.invalidate(channelDetailsProvider(_channelId));
        await tester.pumpAndSettle();
        expect(payload['ephemeralLabel'], contains('Cleanup is due now'));
        expect(payload['subtitle'], isEmpty);
        current = conversation();
        container.invalidate(channelDetailsProvider(_channelId));
        await tester.pumpAndSettle();
        expect(payload['ephemeralLabel'], isNull);
        expect(payload['subtitle'], isNot(contains('Temporary')));
        await tester.pumpWidget(const SizedBox());
        debugDefaultTargetPlatformOverride = null;
      });
    }

    for (final participants in [
      const ['self', 'alice'],
      const ['self', 'alice', 'bob'],
    ]) {
      testWidgets(
        'native DM title opens conversation details for ${participants.length} members',
        (tester) async {
          debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
          addTearDown(() => debugDefaultTargetPlatformOverride = null);
          final dm = Channel(
            id: _channelId,
            name: 'DM',
            channelType: 'dm',
            visibility: 'private',
            description: '',
            createdBy: 'self',
            createdAt: DateTime(2025),
            memberCount: participants.length,
            participants: participants,
            participantPubkeys: participants,
            isMember: true,
          );
          await tester.pumpWidget(
            _buildTestable(
              messages: const [],
              channel: dm,
              huddleCurrentPubkey: 'self',
              members: [
                for (final pubkey in participants)
                  ChannelMember(
                    pubkey: pubkey,
                    role: 'member',
                    joinedAt: DateTime(2025),
                  ),
              ],
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
                'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
              },
            ),
          );
          await tester.pumpAndSettle();
          final view = tester.widget<UiKitView>(
            find.byWidgetPredicate(
              (widget) =>
                  widget is UiKitView &&
                  widget.viewType == 'buzz/ios_navigation_bar',
            ),
          );
          expect(view.creationParams, containsPair('titleEnabled', true));
          final header = view.creationParams! as Map;
          expect(header['subtitle'], '');
          expect(header['titlePresenceColor'], isNull);
          expect(
            ((view.creationParams! as Map)['actions'] as List)
                .cast<Map>()
                .where(
                  (action) =>
                      action['symbol'] == 'person.2' ||
                      action['symbol'] == 'ellipsis',
                ),
            isEmpty,
          );
          const bridge = MethodChannel('buzz/ios_navigation_bar/497');
          tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            bridge,
            (_) async => null,
          );
          addTearDown(
            () => tester.binding.defaultBinaryMessenger
                .setMockMethodCallHandler(bridge, null),
          );
          view.onPlatformViewCreated!(497);
          await tester.pump();
          await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
            bridge.name,
            bridge.codec.encodeMethodCall(const MethodCall('action', 'title')),
            (_) {},
          );
          await tester.pumpAndSettle();
          expect(find.byType(ChannelDetailsPage), findsOneWidget);
          expect(
            find.byKey(const ValueKey('channel-details-edit-action')),
            findsNothing,
          );
          expect(
            find.byKey(const ValueKey('channel-details-members-row')),
            findsNothing,
          );
          expect(
            tester
                .widget<ChannelDetailsPage>(find.byType(ChannelDetailsPage))
                .channel
                .id,
            dm.id,
          );
          expect(
            find.descendant(
              of: find.byKey(const ValueKey('channel-details-name')),
              matching: find.text(
                participants.length == 2 ? 'Alice' : 'Alice, Bob',
              ),
            ),
            findsOneWidget,
          );
          expect(
            find.byKey(const ValueKey('dm-details-avatar')),
            participants.length == 2 ? findsOneWidget : findsNothing,
          );
          expect(
            find.byKey(const ValueKey('channel-details-members-card')),
            participants.length == 2 ? findsNothing : findsOneWidget,
          );
          expect(tester.takeException(), isNull);
          await tester.pumpWidget(const SizedBox());
          debugDefaultTargetPlatformOverride = null;
        },
      );
    }

    testWidgets(
      'native channel header opens settings and leaves Huddle in the menu',
      (tester) async {
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);
        await tester.pumpWidget(_buildTestable(messages: const []));
        await tester.pumpAndSettle();
        final view = tester.widget<UiKitView>(
          find.byWidgetPredicate(
            (widget) =>
                widget is UiKitView &&
                widget.viewType == 'buzz/ios_navigation_bar',
          ),
        );
        final payload = view.creationParams! as Map<String, Object?>;
        expect(payload['title'], 'general');
        expect(payload['subtitle'], '');
        expect(
          payload['titleMaxWidth'],
          closeTo(
            tester
                    .getSize(find.byKey(const ValueKey('composer-surface')))
                    .width *
                2 /
                3,
            0.5,
          ),
        );
        expect(payload['titleEnabled'], isTrue);
        expect(payload['actions'], isEmpty);
        const channel = MethodChannel('buzz/ios_navigation_bar/97');
        tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          channel,
          (_) async => null,
        );
        addTearDown(
          () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
            channel,
            null,
          ),
        );
        view.onPlatformViewCreated!(97);
        await tester.pump();
        await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
          channel.name,
          channel.codec.encodeMethodCall(const MethodCall('action', 'title')),
          (_) {},
        );
        await tester.pumpAndSettle();
        expect(find.byType(ChannelDetailsPage), findsOneWidget);
        expect(tester.takeException(), isNull);
        await tester.pumpWidget(const SizedBox());
        debugDefaultTargetPlatformOverride = null;
      },
    );

    testWidgets(
      'keeps the native iOS glass header aligned at large text sizes',
      (tester) async {
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);

        final message = _textMsg(
          id: 'avatar-alignment',
          pubkey: 'alice',
          content: 'Hello',
          createdAt: 1000,
        );

        await tester.pumpWidget(
          _buildTestable(
            messages: [message],
            textScaler: const TextScaler.linear(2),
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
            home: Builder(
              builder: (context) => Scaffold(
                body: TextButton(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ChannelDetailPage(channel: _testChannel),
                    ),
                  ),
                  child: const Text('Open channel'),
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.text('Open channel'));
        await tester.pumpAndSettle();

        final nativeView = tester.widget<UiKitView>(
          find.byWidgetPredicate(
            (widget) =>
                widget is UiKitView &&
                widget.viewType == 'buzz/ios_navigation_bar',
          ),
        );
        expect(nativeView.viewType, 'buzz/ios_navigation_bar');
        expect(nativeView.creationParams, containsPair('back', true));
        expect(nativeView.creationParams, containsPair('title', 'general'));
        expect(tester.takeException(), isNull);
        debugDefaultTargetPlatformOverride = null;
      },
    );

    for (final platform in [TargetPlatform.android, TargetPlatform.iOS]) {
      testWidgets(
        'keeps a narrow long channel title aligned on ${platform.name}',
        (tester) async {
          final previousPlatform = debugDefaultTargetPlatformOverride;
          debugDefaultTargetPlatformOverride = platform;
          addTearDown(
            () => debugDefaultTargetPlatformOverride = previousPlatform,
          );
          tester.view.physicalSize = const Size(320, 700);
          tester.view.devicePixelRatio = 1;
          addTearDown(tester.view.reset);
          final channel = _testChannel.copyWith(
            name: 'a-very-long-channel-name-that-must-truncate',
          );

          await tester.pumpWidget(
            _buildTestable(
              messages: const [],
              channel: channel,
              home: Builder(
                builder: (context) => Scaffold(
                  body: TextButton(
                    onPressed: () => Navigator.of(context).push(
                      MaterialPageRoute<void>(
                        builder: (_) => ChannelDetailPage(channel: channel),
                      ),
                    ),
                    child: const Text('Open channel'),
                  ),
                ),
              ),
            ),
          );
          await tester.pumpAndSettle();

          await tester.tap(find.text('Open channel'));
          await tester.pumpAndSettle();

          if (platform == TargetPlatform.iOS) {
            final nativeView = tester.widget<UiKitView>(
              find.byWidgetPredicate(
                (widget) =>
                    widget is UiKitView &&
                    widget.viewType == 'buzz/ios_navigation_bar',
              ),
            );
            expect(nativeView.viewType, 'buzz/ios_navigation_bar');
            expect(
              nativeView.creationParams,
              containsPair('title', channel.name),
            );
            expect(
              tester
                  .getSize(
                    find.byWidgetPredicate(
                      (widget) =>
                          widget is UiKitView &&
                          widget.viewType == 'buzz/ios_navigation_bar',
                    ),
                  )
                  .width,
              320,
            );
            expect(tester.takeException(), isNull);
            debugDefaultTargetPlatformOverride = previousPlatform;
            return;
          }

          final title = tester.renderObject<RenderParagraph>(
            find.byKey(const ValueKey('channel-header-name')),
          );
          // The inline portrait leaves room for a truncating title on narrow screens.
          expect(title.size.width, greaterThan(40));
          expect(
            title.size.width,
            lessThanOrEqualTo((320 - 24) * 0.85 * 2 / 3),
          );
          final titleDidExceedMaxLines = title.didExceedMaxLines;
          final pill = tester.getRect(
            find.byKey(const ValueKey('channel-header-settings-trigger')),
          );
          expect(pill.left - tester.getRect(find.byTooltip('Back')).right, 16);
          expect(pill.center.dy, tester.getCenter(find.byTooltip('Back')).dy);
          debugDefaultTargetPlatformOverride = previousPlatform;
          expect(titleDidExceedMaxLines, isTrue);
          expect(tester.takeException(), isNull);
        },
      );
    }

    for (final isDm in [false, true]) {
      testWidgets('Android inline title fits large text dm=$isDm', (
        tester,
      ) async {
        tester.view.physicalSize = const Size(320, 700);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        final channel = isDm
            ? Channel(
                id: _channelId,
                name: 'DM',
                channelType: 'dm',
                visibility: 'private',
                description: '',
                createdBy: 'self',
                createdAt: DateTime(2025),
                memberCount: 2,
                participants: const ['Self', 'A very long counterpart name'],
                participantPubkeys: const ['self', 'alice'],
                isMember: true,
              )
            : _testChannel.copyWith(name: 'a-very-long-channel-name');
        await tester.pumpWidget(
          _buildTestable(
            messages: const [],
            channel: channel,
            textScaler: const TextScaler.linear(2),
            home: Builder(
              builder: (context) => Scaffold(
                body: TextButton(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ChannelDetailPage(channel: channel),
                    ),
                  ),
                  child: const Text('Open conversation'),
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.text('Open conversation'));
        await tester.pumpAndSettle();
        final prefix = isDm ? 'dm' : 'channel';
        final title = tester.getRect(
          find.byKey(ValueKey('$prefix-header-text-stack')),
        );
        expect(
          tester
                  .getRect(
                    find.byKey(ValueKey('$prefix-header-settings-trigger')),
                  )
                  .left -
              tester.getRect(find.byTooltip('Back')).right,
          16,
        );
        expect(
          title.left,
          greaterThanOrEqualTo(tester.getRect(find.byTooltip('Back')).right),
        );
        expect(
          title.right,
          lessThanOrEqualTo(
            isDm
                ? tester.getRect(find.byTooltip('Start Huddle')).left
                : tester.view.physicalSize.width / tester.view.devicePixelRatio,
          ),
        );
        expect(tester.takeException(), isNull);
        await tester.tap(
          find.byKey(ValueKey('$prefix-header-settings-trigger')),
        );
        await tester.pumpAndSettle();
        expect(find.byType(ChannelDetailsPage), findsOneWidget);
        expect(tester.takeException(), isNull);
      });
    }

    testWidgets(
      'shows a tappable channel name and portraits without a member subtitle',
      (tester) async {
        await tester.pumpWidget(
          _buildTestable(
            messages: [],
            members: List.generate(
              5,
              (index) => ChannelMember(
                pubkey: 'member-$index',
                role: 'member',
                joinedAt: DateTime(2025),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(find.text('general'), findsOneWidget);
        expect(find.text('5 members'), findsNothing);
        expect(find.byKey(const ValueKey('dm-header-avatar')), findsOneWidget);
        expect(find.byTooltip('View members'), findsNothing);
        expect(find.byTooltip('Channel actions'), findsNothing);

        await tester.tap(find.byKey(const ValueKey('dm-header-avatar')));
        await tester.pumpAndSettle();

        expect(find.text('Channel settings'), findsNothing);
        expect(
          find.byKey(const ValueKey('channel-details-collapsed-title')),
          findsNothing,
        );
        expect(
          find.byKey(const ValueKey('channel-details-avatar')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('channel-details-name')),
          findsOneWidget,
        );
        expect(find.text('General discussion'), findsOneWidget);

        expect(find.text('Preferences'), findsNothing);
        expect(find.text('5 members'), findsOneWidget);
        expect(find.text('Mute'), findsOneWidget);
        expect(find.text('Edit'), findsOneWidget);
        expect(find.text('Actions'), findsNothing);
        expect(find.byTooltip('Back'), findsOneWidget);

        var detailsAppBar = tester.widget<FrostedAppBar>(
          find.byType(FrostedAppBar).last,
        );
        expect(detailsAppBar.frosted, isFalse);

        expect(detailsAppBar.centerTitle, isTrue);

        final descriptionBottom = tester
            .getRect(find.byKey(const ValueKey('channel-details-description')))
            .bottom;
        final firstActionTop = tester
            .getRect(find.byKey(const ValueKey('channel-details-read-action')))
            .top;
        expect(firstActionTop - descriptionBottom, closeTo(Grid.sm, 0.5));
        expect(
          tester
              .getSize(
                find.byKey(const ValueKey('channel-details-read-action')),
              )
              .height,
          68 + (Grid.xxs * 2),
        );

        await _scrollDetailsTo(tester, find.text('5 members'));
        final membersLabelTop = tester.getRect(find.text('5 members')).top;
        expect(membersLabelTop, greaterThanOrEqualTo(0));
        expect(
          tester
              .widget<AppListCard>(
                find.byKey(const ValueKey('channel-details-members-card')),
              )
              .verticalPadding,
          Grid.twelve,
        );
        expect(find.text('Channel'), findsNothing);

        await tester.drag(
          find.byKey(const ValueKey('channel-details-page-list')),
          const Offset(0, -300),
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('channel-details-collapsed-title')),
          findsOneWidget,
        );
        final collapsedTitle = find.byKey(
          const ValueKey('channel-details-collapsed-title'),
        );
        expect(
          tester.getCenter(collapsedTitle).dx,
          closeTo(tester.getCenter(find.byType(FrostedAppBar).last).dx, 0.5),
        );
        expect(find.text('Channel'), findsNothing);
        detailsAppBar = tester.widget<FrostedAppBar>(
          find.byType(FrostedAppBar).last,
        );
        expect(detailsAppBar.frosted, isTrue);

        expect(
          tester
              .widget<AppListCard>(
                find.byKey(const ValueKey('channel-details-channel-card')),
              )
              .verticalPadding,
          Grid.twelve,
        );

        await tester.tap(find.byTooltip('Back'));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('channel-header-settings-trigger')),
          findsOneWidget,
        );
      },
    );

    testWidgets(
      'Android private channel title announces privacy without a lock',
      (tester) async {
        final privateChannel = Channel(
          id: _channelId,
          name: 'secret',
          channelType: 'stream',
          visibility: 'private',
          description: 'Private channel',
          createdBy: 'abc',
          createdAt: DateTime(2025),
          memberCount: 3,
          isMember: true,
        );

        await tester.pumpWidget(
          _buildTestable(messages: [], channel: privateChannel),
        );
        await tester.pumpAndSettle();

        expect(find.text('secret'), findsOneWidget);
        expect(find.byIcon(BuzzIcons.lock), findsNothing);
        expect(
          find.bySemanticsLabel('secret, Private channel'),
          findsOneWidget,
        );
      },
    );
  });

  group('Error and loading states', () {
    Widget errorScope(ChannelMessagesNotifier notifier) => ProviderScope(
      overrides: [
        channelMessagesProvider(_channelId).overrideWith(() => notifier),
        channelTypingProvider(
          _channelId,
        ).overrideWith(() => _FakeTypingNotifier([])),
        userCacheProvider.overrideWith(() => _FakeUserCacheNotifier({})),
        channelsProvider.overrideWith(
          () => _FakeChannelsNotifier([_testChannel]),
        ),
        relayClientProvider.overrideWithValue(
          RelayClient(baseUrl: 'http://localhost:3000'),
        ),
        savedPrefsProvider.overrideWithValue(_testPrefs),
      ],
      child: MaterialApp(
        theme: AppTheme.light(),
        home: ChannelDetailPage(channel: _testChannel),
      ),
    );
    final retry = find.byKey(const ValueKey('load-error-retry'));

    for (final (name, error) in [
      (
        'deadline',
        RelayException(503, '{"error":"query timed out"}') as Object,
      ),
      ('ordinary error', Exception('bridge down') as Object),
    ]) {
      testWidgets('Retry after a $name loads once', (tester) async {
        final notifier = _RetryCountingMessagesNotifier(
          () => AsyncError(error, StackTrace.current),
        );
        await tester.pumpWidget(errorScope(notifier));
        await tester.pumpAndSettle();
        expect(find.text('Failed to load messages'), findsOneWidget);
        expect(notifier.loads, 1);
        final before = notifier.loads;
        notifier.nextResult = () => const AsyncData([]);
        await tester.tap(retry);
        await tester.pumpAndSettle();
        expect(notifier.loads, before + 1);
        expect(retry, findsNothing);
      });
    }

    testWidgets('no Retry while messages load', (tester) async {
      final notifier = _RetryCountingMessagesNotifier(
        () => const AsyncLoading(),
      );
      await tester.pumpWidget(errorScope(notifier));
      await tester.pump();
      expect(retry, findsNothing);
      expect(find.text('Failed to load messages'), findsNothing);
    });

    testWidgets('shows error message on failure', (tester) async {
      await tester.pumpWidget(
        ProviderScope(
          overrides: [
            channelMessagesProvider(
              _channelId,
            ).overrideWith(() => _ErrorMessagesNotifier()),
            channelTypingProvider(
              _channelId,
            ).overrideWith(() => _FakeTypingNotifier([])),
            userCacheProvider.overrideWith(() => _FakeUserCacheNotifier({})),
            channelsProvider.overrideWith(
              () => _FakeChannelsNotifier([_testChannel]),
            ),
            relayClientProvider.overrideWithValue(
              RelayClient(baseUrl: 'http://localhost:3000'),
            ),
            savedPrefsProvider.overrideWithValue(_testPrefs),
          ],
          child: MaterialApp(
            theme: AppTheme.light(),
            home: ChannelDetailPage(channel: _testChannel),
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Failed to load messages'), findsOneWidget);
    });
  });

  group('Mixed message timeline', () {
    testWidgets('interleaves text and system messages correctly', (
      tester,
    ) async {
      final messages = [
        _systemMsg(
          id: 'sys1',
          payload: {'type': 'channel_created', 'actor': 'alice'},
          createdAt: 900,
        ),
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'Welcome everyone!',
          createdAt: 1000,
        ),
        _systemMsg(
          id: 'sys2',
          payload: {'type': 'member_joined', 'actor': 'alice', 'target': 'bob'},
          createdAt: 1100,
        ),
        _textMsg(
          id: 'msg2',
          pubkey: 'bob',
          content: 'Thanks for the invite!',
          createdAt: 1200,
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: messages,
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Alice'), findsNWidgets(3));
      expect(findRichText('created this conversation'), findsOneWidget);
      expect(findRichText('Welcome everyone!'), findsOneWidget);
      expect(find.text('Bob'), findsNWidgets(2));
      expect(findRichText(' to the conversation'), findsOneWidget);
      expect(findRichText('Thanks for the invite!'), findsOneWidget);
    });
  });

  group('Message row thread navigation', () {
    testWidgets('a local reply makes its thread immediately tappable', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdLocalDashRoot,
        pubkey: 'alice',
        content: 'Start a local thread',
      );
      final reply = _textMsg(
        id: 'local-reply',
        pubkey: 'self',
        content: 'Waiting for relay echo',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdLocalDashRoot, '', 'reply'],
        ],
      );
      final query = Completer<List<NostrEvent>>();
      final notifier = _FakeMessagesNotifier([root]);
      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          messagesNotifier: notifier,
          pendingThreadReplies: {threadIdLocalDashRoot: query.future},
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(findRichText('Start a local thread'));
      await tester.pumpAndSettle();
      expect(find.byType(ThreadDetailPage), findsNothing);

      notifier.addLocalMessage(reply);
      notifier.completeLocalMessage('local-reply');
      await tester.pumpAndSettle();
      await tester.tap(findRichText('Start a local thread'));
      await tester.pumpAndSettle();
      expect(find.byType(ThreadDetailPage), findsOneWidget);
      expect(findRichText('Waiting for relay echo'), findsOneWidget);

      query.complete([reply]);
      await tester.pumpAndSettle();
      await tester.pageBack();
      await tester.pumpAndSettle();
      await tester.tap(findRichText('Start a local thread'));
      await tester.pumpAndSettle();
      expect(find.byType(ThreadDetailPage), findsOneWidget);
      expect(findRichText('Waiting for relay echo'), findsOneWidget);
    });

    testWidgets(
      'pending recount renders a lower-bound count and remains tappable',
      (tester) async {
        final root = _textMsg(
          id: 'overflow-root',
          pubkey: 'alice',
          content: 'Overflow thread',
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [root],
            messagesNotifier: _FakeMessagesNotifier(
              [root],
              summaries: const {
                'overflow-root': ChannelWindowThreadSummary(
                  replyCount: 256,
                  descendantCount: 256,
                  lastReplyAt: 1100,
                  participantPubkeys: ['bob'],
                  isLowerBound: true,
                ),
              },
            ),
            threadReplies: const {'overflow-root': []},
          ),
        );
        await tester.pumpAndSettle();
        expect(findRichText('256+ replies'), findsOneWidget);
        await tester.tap(findRichText('Overflow thread'));
        await tester.pumpAndSettle();
        expect(find.byType(ThreadDetailPage), findsOneWidget);
      },
    );

    testWidgets(
      'unknown deletion hides the number while preserving thread navigation',
      (tester) async {
        final root = _textMsg(
          id: 'overflow-root',
          pubkey: 'alice',
          content: 'Overflow thread',
        );
        await tester.pumpWidget(
          _buildTestable(
            messages: [root],
            messagesNotifier: _FakeMessagesNotifier(
              [root],
              summaries: const {
                'overflow-root': ChannelWindowThreadSummary(
                  replyCount: 256,
                  descendantCount: 256,
                  lastReplyAt: 1100,
                  participantPubkeys: ['bob'],
                  isCountPending: true,
                ),
              },
            ),
            threadReplies: const {'overflow-root': []},
          ),
        );
        await tester.pumpAndSettle();
        expect(findRichText('Replies'), findsOneWidget);
        await tester.tap(findRichText('Overflow thread'));
        await tester.pumpAndSettle();
        expect(find.byType(ThreadDetailPage), findsOneWidget);
      },
    );

    testWidgets('tapping a message with unloaded replies opens its thread', (
      tester,
    ) async {
      final root = _textMsg(
        id: 'remote-root',
        pubkey: 'alice',
        content: 'Replies are on the relay',
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          messagesNotifier: _FakeMessagesNotifier(
            [root],
            summaries: const {
              'remote-root': ChannelWindowThreadSummary(
                replyCount: 1,
                descendantCount: 1,
                lastReplyAt: 1100,
                participantPubkeys: ['bob'],
              ),
            },
          ),
          threadReplies: const {'remote-root': []},
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(findRichText('Replies are on the relay'));
      await tester.pumpAndSettle();
      expect(find.byType(ThreadDetailPage), findsOneWidget);
    });

    for (final directReplies in [0, 1]) {
      testWidgets(
        'cold broadcast row with $directReplies relay-only direct replies',
        (tester) async {
          final root = _textMsg(
            id: threadIdOuterDashRoot,
            pubkey: 'bob',
            content: 'Outer root',
          );
          final broadcast = _textMsg(
            id: 'broadcast-reply',
            pubkey: 'alice',
            content: 'Broadcast reply with unloaded children',
            extraTags: const [
              ['e', threadIdOuterDashRoot, '', 'root'],
              ['e', threadIdOuterDashRoot, '', 'reply'],
              ['broadcast', '1'],
            ],
          );
          await tester.pumpWidget(
            _buildTestable(
              messages: [root, broadcast],
              messagesNotifier: _FakeMessagesNotifier(
                [root, broadcast],
                summaries: {
                  'broadcast-reply': ChannelWindowThreadSummary(
                    replyCount: directReplies,
                    descendantCount: 0,
                    lastReplyAt: 1100,
                    participantPubkeys: const ['bob'],
                  ),
                },
              ),
              threadReplies: const {'broadcast-reply': []},
            ),
          );
          await tester.pumpAndSettle();
          await tester.tap(
            findRichText('Broadcast reply with unloaded children'),
          );
          await tester.pumpAndSettle();
          expect(
            find.byType(ThreadDetailPage),
            directReplies > 0 ? findsOneWidget : findsNothing,
          );
        },
      );
    }

    for (final hasReplies in [false, true]) {
      testWidgets(
        hasReplies
            ? 'tapping a message with replies opens its thread'
            : 'tapping a message without replies stays in the channel',
        (tester) async {
          final root = _textMsg(
            id: threadIdTapDashRoot,
            pubkey: 'alice',
            content: 'Tap this message',
          );
          final replies = [
            if (hasReplies)
              _textMsg(
                id: 'tap-reply',
                pubkey: 'bob',
                content: 'A reply',
                createdAt: 1100,
                extraTags: const [
                  ['e', threadIdTapDashRoot, '', 'reply'],
                ],
              ),
          ];
          await tester.pumpWidget(
            _buildTestable(
              messages: [root, ...replies],
              threadReplies: {threadIdTapDashRoot: replies},
            ),
          );
          await tester.pumpAndSettle();

          await tester.tap(findRichText('Tap this message'));
          await tester.pumpAndSettle();

          expect(
            find.byType(ThreadDetailPage),
            hasReplies ? findsOneWidget : findsNothing,
          );
          if (!hasReplies) {
            await tester.longPress(findRichText('Tap this message'));
            await tester.pumpAndSettle();
            await tester.tap(find.text('Reply'));
            await tester.pumpAndSettle();
            expect(find.byType(ThreadDetailPage), findsOneWidget);
          }
        },
      );
    }
  });

  group('Deep-link navigation', () {
    testWidgets('fades the target highlight in after the thread route lands', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final target = _textMsg(
        id: 'target',
        pubkey: 'bob',
        content: 'Target reply',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final timelineMessages = formatTimeline([root, target]);
      final threadHead = timelineMessages.firstWhere(
        (message) => message.id == root.id,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, target],
          threadReplies: {
            threadIdRoot: [target],
          },
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: Builder(
            builder: (context) => Scaffold(
              body: Center(
                child: TextButton(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ThreadDetailPage(
                        threadHead: threadHead,
                        allMessages: timelineMessages,
                        channelId: _testChannel.id,
                        currentPubkey: null,
                        isMember: true,
                        isArchived: false,
                        initialMessageId: 'target',
                      ),
                    ),
                  ),
                  child: const Text('Open highlighted thread'),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Open highlighted thread'));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 1));

      final threadRoute =
          ModalRoute.of(tester.element(find.byType(ThreadDetailPage)))!
              as MaterialPageRoute<void>;
      expect(threadRoute.animation!.status, AnimationStatus.forward);
      final transitionDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(transitionDecoration.color, Colors.transparent);

      await tester.pump(threadRoute.transitionDuration);
      expect(threadRoute.animation!.status, AnimationStatus.completed);
      await tester.pump();
      await tester.pump();
      final landedDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(landedDecoration.color, Colors.transparent);

      await tester.pump(const Duration(milliseconds: 50));
      await tester.pump(const Duration(milliseconds: 150));
      final enteringDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(enteringDecoration.color!.a, greaterThan(0));
      expect(enteringDecoration.color!.a, lessThan(0.12));

      await tester.pump(const Duration(milliseconds: 150));
      final visibleDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(visibleDecoration.color!.a, closeTo(0.12, 0.001));
    });

    testWidgets('waits for a delayed target jump before highlighting', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];
      final timelineMessages = formatTimeline([root, ...replies]);
      final threadHead = timelineMessages.first;
      final replyCompleter = Completer<List<NostrEvent>>();

      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          pendingThreadReplies: {threadIdRoot: replyCompleter.future},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: Builder(
            builder: (context) => Scaffold(
              body: Center(
                child: TextButton(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ThreadDetailPage(
                        threadHead: threadHead,
                        allMessages: timelineMessages,
                        channelId: _testChannel.id,
                        currentPubkey: null,
                        isMember: true,
                        isArchived: false,
                        initialMessageId: 'reply-30',
                      ),
                    ),
                  ),
                  child: const Text('Open delayed thread'),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Open delayed thread'));
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 4));

      expect(
        find.byKey(const ValueKey('thread-message-group-reply-30')),
        findsNothing,
      );

      replyCompleter.complete(replies);
      // Flush hydration, target placement, and the paint gate without
      // advancing the 50 ms highlight delay through the Latest control's own
      // entrance animation.
      for (var frame = 0; frame < 8; frame += 1) {
        await tester.pump();
      }

      final target = find.byKey(const ValueKey('thread-message-reply-30'));
      expect(target, findsOneWidget);
      final landedDecoration =
          tester.widget<DecoratedBox>(target).decoration as BoxDecoration;
      expect(landedDecoration.color, Colors.transparent);

      await tester.pump(const Duration(milliseconds: 50));
      await tester.pump(const Duration(milliseconds: 150));
      final enteringDecoration =
          tester.widget<DecoratedBox>(target).decoration as BoxDecoration;
      expect(enteringDecoration.color!.a, greaterThan(0));
      expect(enteringDecoration.color!.a, lessThan(0.12));
    });

    testWidgets('waits for a retry before jumping to a hydrated target', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final target = _textMsg(
        id: 'target',
        pubkey: 'bob',
        content: 'Hydrated target',
        createdAt: 1400,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final earlierReplies = [
        for (var i = 0; i < 30; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];
      final timelineMessages = formatTimeline([root, target]);
      final firstAttempt = Completer<List<NostrEvent>>();
      var attempts = 0;

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, target],
          providerRetry: (retryCount, _) =>
              retryCount == 0 ? const Duration(seconds: 30) : null,
          localThreadReplies: {
            threadIdRoot: [target],
          },
          threadReplyLoaders: {
            threadIdRoot: () {
              attempts++;
              if (attempts == 1) return firstAttempt.future;
              return Future.value([...earlierReplies, target]);
            },
          },
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: ThreadDetailPage(
            threadHead: timelineMessages.first,
            allMessages: timelineMessages,
            channelId: _testChannel.id,
            currentPubkey: null,
            isMember: true,
            isArchived: false,
            initialMessageId: 'target',
          ),
        ),
      );
      await tester.pump();
      firstAttempt.completeError(Exception('transient thread query failure'));
      await tester.pump();
      await tester.pump();

      final targetFinder = find.byKey(const ValueKey('thread-message-target'));
      expect(targetFinder, findsOneWidget);
      final retryingDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(retryingDecoration.color, Colors.transparent);
      expect(attempts, 1);

      await tester.pump(const Duration(milliseconds: 50));
      await tester.pump(const Duration(milliseconds: 150));
      final stillRetryingDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(stillRetryingDecoration.color, Colors.transparent);

      await tester.pump(const Duration(milliseconds: 2800));
      expect(attempts, 1);
      final expiredJumpDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(expiredJumpDecoration.color, Colors.transparent);

      await tester.pump(const Duration(seconds: 30));
      // Settle the retry's microtasks without advancing the shared Latest
      // control's entrance animation past the highlight's 50 ms delay.
      for (var frame = 0; frame < 8; frame += 1) {
        await tester.pump();
      }

      expect(attempts, 2);
      expect(
        find.byKey(const ValueKey('thread-message-group-target')),
        findsOneWidget,
      );
      final landedDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(landedDecoration.color, Colors.transparent);

      await tester.pump(const Duration(milliseconds: 50));
      await tester.pump(const Duration(milliseconds: 150));
      final highlightedDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(highlightedDecoration.color!.a, greaterThan(0));
    });

    testWidgets('highlights a hydrated target after the thread query fails', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final target = _textMsg(
        id: 'target',
        pubkey: 'bob',
        content: 'Hydrated target',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final timelineMessages = formatTimeline([root, target]);
      final replyCompleter = Completer<List<NostrEvent>>();

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, target],
          pendingThreadReplies: {threadIdRoot: replyCompleter.future},
          disableRetries: true,
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: ThreadDetailPage(
            threadHead: timelineMessages.first,
            allMessages: timelineMessages,
            channelId: _testChannel.id,
            currentPubkey: null,
            isMember: true,
            isArchived: false,
            initialMessageId: 'target',
          ),
        ),
      );
      await tester.pumpAndSettle();

      final targetFinder = find.byKey(const ValueKey('thread-message-target'));
      expect(targetFinder, findsOneWidget);
      final loadingDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(loadingDecoration.color, Colors.transparent);

      replyCompleter.completeError(Exception('thread query failed'));
      for (var i = 0; i < 8; i++) {
        await tester.pump();
      }
      await tester.pump(const Duration(milliseconds: 50));
      await tester.pump(const Duration(milliseconds: 150));

      final highlightedDecoration =
          tester.widget<DecoratedBox>(targetFinder).decoration as BoxDecoration;
      expect(highlightedDecoration.color!.a, greaterThan(0));
      expect(highlightedDecoration.color!.a, lessThan(0.12));
    });

    testWidgets(
      'same-second cached replies keep their order as the query lands',
      (tester) async {
        final root = _textMsg(
          id: threadIdRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        NostrEvent reply(String id, String ms) => _textMsg(
          id: id,
          pubkey: 'bob',
          content: 'Reply $id',
          createdAt: 1100,
          extraTags: [
            ['e', threadIdRoot, '', 'reply'],
            ['ms', ms],
          ],
        );
        // Millisecond order is the reverse of id order.
        final z = reply('z', '100');
        final a = reply('a', '900');
        final timelineMessages = formatTimeline([root, z, a]);
        final replyCompleter = Completer<List<NostrEvent>>();

        await tester.pumpWidget(
          _buildTestable(
            messages: [root, z, a],
            pendingThreadReplies: {threadIdRoot: replyCompleter.future},
            disableRetries: true,
            home: ThreadDetailPage(
              threadHead: timelineMessages.first,
              allMessages: timelineMessages,
              channelId: _testChannel.id,
              currentPubkey: null,
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        for (var i = 0; i < 8; i++) {
          await tester.pump();
        }

        void expectZThenA() {
          expect(
            tester.getTopLeft(find.text('Reply z')).dy,
            lessThan(tester.getTopLeft(find.text('Reply a')).dy),
          );
        }

        expectZThenA();
        replyCompleter.complete([z, a]);
        await tester.pumpAndSettle();
        expectZThenA();
      },
    );

    group('after a first-load deadline', () {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final mid = _textMsg(
        id: threadIdMid,
        pubkey: 'bob',
        content: 'Nested parent',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );

      Future<(_FakeMessagesNotifier, int Function())> openDeadlined(
        WidgetTester tester,
        NostrEvent head,
      ) async {
        var attempts = 0;
        final messages = _FakeMessagesNotifier([root, mid]);
        final timeline = formatTimeline([root, mid]);
        await tester.pumpWidget(
          _buildTestable(
            messages: [root, mid],
            messagesNotifier: messages,
            disableRetries: true,
            threadReplyLoaders: {
              threadIdRoot: () {
                attempts++;
                return Future.error(
                  RelayException(503, '{"error":"query timed out"}'),
                );
              },
            },
            home: ThreadDetailPage(
              threadHead: timeline.firstWhere((m) => m.id == head.id),
              allMessages: timeline,
              channelId: _testChannel.id,
              currentPubkey: 'me',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();
        expect(attempts, 1);
        return (messages, () => attempts);
      }

      NostrEvent liveReply(String id, List<List<String>> tags) => _textMsg(
        id: id,
        pubkey: 'carol',
        content: 'Live $id',
        createdAt: 1200,
        extraTags: tags,
      );

      testWidgets('shows an incoming direct reply', (tester) async {
        final (messages, attempts) = await openDeadlined(tester, root);
        messages.setMessages([
          root,
          mid,
          liveReply('direct', const [
            ['e', threadIdRoot, '', 'reply'],
          ]),
        ]);
        await tester.pumpAndSettle();
        expect(find.text('Live direct'), findsOneWidget);
        expect(find.textContaining('Couldn’t refresh'), findsOneWidget);
        expect(attempts(), 1);
      });

      for (final provisional in [false, true]) {
        testWidgets(
          'Retry ${provisional ? 'beside provisional replies' : 'in the empty state'} '
          'loads once',
          (tester) async {
            // The empty variant has no reply at all, cached or provisional.
            final seed = provisional ? [root, mid] : [root];
            final timeline = formatTimeline(seed);
            var fail = true;
            var loads = 0;
            final messages = _FakeMessagesNotifier(seed);
            await tester.pumpWidget(
              _buildTestable(
                messages: seed,
                messagesNotifier: messages,
                disableRetries: true,
                threadReplyLoaders: {
                  threadIdRoot: () {
                    loads++;
                    if (!fail) return Future.value(const <NostrEvent>[]);
                    return Future.error(
                      RelayException(503, '{"error":"query timed out"}'),
                    );
                  },
                },
                home: ThreadDetailPage(
                  threadHead: timeline.firstWhere((m) => m.id == threadIdRoot),
                  allMessages: timeline,
                  channelId: _testChannel.id,
                  currentPubkey: 'me',
                  isMember: true,
                  isArchived: false,
                ),
              ),
            );
            await tester.pumpAndSettle();
            final retry = find.byKey(const ValueKey('thread-replies-retry'));
            if (provisional) {
              messages.setMessages([
                root,
                mid,
                liveReply('direct', const [
                  ['e', threadIdRoot, '', 'reply'],
                ]),
              ]);
              await tester.pumpAndSettle();
              expect(find.text('Live direct'), findsOneWidget);
            } else {
              expect(find.text('Couldn’t load replies'), findsOneWidget);
            }
            expect(retry, findsOneWidget);
            final target = tester.getSize(retry);
            expect(
              target.width,
              greaterThanOrEqualTo(kMinInteractiveDimension),
            );
            expect(
              target.height,
              greaterThanOrEqualTo(kMinInteractiveDimension),
            );
            final before = loads;
            fail = false;
            await tester.tap(retry);
            await tester.pumpAndSettle();
            expect(loads, before + 1);
            expect(retry, findsNothing);
          },
        );
      }

      testWidgets('no replies Retry while the scan loads', (tester) async {
        final timeline = formatTimeline([root, mid]);
        await tester.pumpWidget(
          _buildTestable(
            messages: [root, mid],
            threadReplyLoaders: {
              threadIdRoot: () => Completer<List<NostrEvent>>().future,
            },
            home: ThreadDetailPage(
              threadHead: timeline.firstWhere((m) => m.id == threadIdRoot),
              allMessages: timeline,
              channelId: _testChannel.id,
              currentPubkey: 'me',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pump();
        await tester.pump();
        expect(find.textContaining('Couldn’t'), findsNothing);
        expect(
          find.byKey(const ValueKey('thread-replies-retry')),
          findsNothing,
        );
      });

      testWidgets('shows an incoming nested reply', (tester) async {
        final (messages, attempts) = await openDeadlined(tester, mid);
        messages.setMessages([
          root,
          mid,
          liveReply('nested', const [
            ['e', threadIdRoot, '', 'root'],
            ['e', threadIdMid, '', 'reply'],
          ]),
        ]);
        await tester.pumpAndSettle();
        expect(find.text('Live nested'), findsOneWidget);
        expect(attempts(), 1);
      });

      testWidgets('keeps a sent reply visible after acceptance', (
        tester,
      ) async {
        final (messages, attempts) = await openDeadlined(tester, root);
        final sent = _textMsg(
          id: 'sent',
          pubkey: 'me',
          content: 'My reply',
          createdAt: 1300,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ThreadDetailPage)),
        );
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdRoot,
        );
        container.read(threadLocalRepliesProvider(args).notifier).add(sent);
        await tester.pumpAndSettle();
        expect(find.text('My reply'), findsOneWidget);
        // Acceptance: the confirmed reply moves from the optimistic overlay
        // into the channel cache (cacheConfirmedThreadReplies).
        messages.setMessages([root, mid, sent]);
        container.read(threadLocalRepliesProvider(args).notifier).confirm({
          'sent',
        });
        await tester.pumpAndSettle();
        expect(find.text('My reply'), findsOneWidget);
        expect(attempts(), 1);
      });
    });

    for (final variant in ['valid', 'uppercase', 'trailing malformed']) {
      String marker(String id) =>
          variant == 'uppercase' ? id.toUpperCase() : id;
      testWidgets(
        'push tap highlights its exact reply after newer arrivals: $variant',
        (tester) async {
          pendingPushNotificationLink.value = null;
          installBuzzPushMethodHandler();
          addTearDown(() {
            pendingPushNotificationLink.value = null;
          });
          const channel = MethodChannel('buzz/push');
          await TestDefaultBinaryMessengerBinding
              .instance
              .defaultBinaryMessenger
              .handlePlatformMessage(
                channel.name,
                channel.codec.encodeMethodCall(
                  const MethodCall('notificationOpened', {
                    'eventId': 'target',
                    'communityId': 'community',
                    'channelId': _channelId,
                    'threadRootId': threadIdParent,
                  }),
                ),
                (_) {},
              );
          final link = pendingPushNotificationLink.value!;
          final root = _textMsg(
            id: threadIdRoot,
            pubkey: 'alice',
            content: 'Outer root',
            createdAt: 1000,
          );
          final parent = _textMsg(
            id: threadIdParent,
            pubkey: 'alice',
            content: 'Containing thread',
            createdAt: 1100,
            extraTags: [
              ['e', marker(threadIdRoot), '', 'reply'],
            ],
          );
          final target = _textMsg(
            id: 'target',
            pubkey: 'alice',
            content: 'Notification reply',
            createdAt: 1200,
            extraTags: [
              ['e', marker(threadIdRoot), '', 'root'],
              ['e', marker(threadIdParent), '', 'reply'],
              if (variant == 'trailing malformed') ['e', 'bad', '', 'reply'],
            ],
          );
          final newer = _textMsg(
            id: 'newer',
            pubkey: 'alice',
            content: 'Newer reply',
            createdAt: 1300,
            extraTags: [
              ['e', marker(threadIdRoot), '', 'root'],
              ['e', marker(threadIdParent), '', 'reply'],
              if (variant == 'trailing malformed') ['e', 'bad', '', 'reply'],
            ],
          );
          await tester.pumpWidget(
            _buildTestable(
              messages: [root, parent, target, newer],
              initialMessageId: link.messageId,
              initialThreadRootId: link.threadRootId,
              threadReplies: {
                threadIdRoot: [parent, target, newer],
              },
            ),
          );
          await tester.pumpAndSettle();
          final page = tester.widget<ThreadDetailPage>(
            find.byType(ThreadDetailPage),
          );
          expect(page.threadHead.id, threadIdParent);
          expect(page.initialMessageId, 'target');
          final decoration =
              tester
                      .widget<DecoratedBox>(
                        find.byKey(const ValueKey('thread-message-target')),
                      )
                      .decoration
                  as BoxDecoration;
          expect(decoration.color!.a, closeTo(0.12, 0.001));
          expect(find.text('Newer reply'), findsOneWidget);
        },
      );
    }

    testWidgets('opens a nested reply in its direct-parent thread', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Outer root',
        createdAt: 1000,
      );
      final parent = _textMsg(
        id: threadIdParent,
        pubkey: 'bob',
        content: 'Nested thread head',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final target = _textMsg(
        id: 'target',
        pubkey: 'carol',
        content: 'Deeply nested target',
        createdAt: 1200,
        extraTags: const [
          ['e', threadIdRoot, '', 'root'],
          ['e', threadIdParent, '', 'reply'],
        ],
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, parent, target],
          initialMessageId: 'target',
          initialThreadRootId: threadIdParent,
          threadReplies: {
            // Relay subtree filtering is keyed by thread_metadata.root_event_id,
            // so nested replies are returned by the outer-root query.
            threadIdRoot: [parent, target],
          },
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            'carol': UserProfile(pubkey: 'carol', displayName: 'Carol'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadPage = tester.widget<ThreadDetailPage>(
        find.byType(ThreadDetailPage),
      );
      expect(threadPage.threadHead.id, threadIdParent);
      expect(threadPage.initialMessageId, 'target');

      final highlighted = tester.widget<DecoratedBox>(
        find.byKey(const ValueKey('thread-message-target')),
      );
      final decoration = highlighted.decoration as BoxDecoration;
      final initialHighlight = decoration.color!;
      expect(initialHighlight, isNot(Colors.transparent));
      expect(initialHighlight.a, closeTo(0.12, 0.001));

      await tester.pump(const Duration(milliseconds: 2999));
      final heldDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(heldDecoration.color, initialHighlight);

      await tester.pump(const Duration(milliseconds: 1));
      await tester.pump(const Duration(milliseconds: 150));

      final fadingDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(fadingDecoration.color!.a, greaterThan(0));
      expect(fadingDecoration.color!.a, lessThan(initialHighlight.a));

      await tester.pump(const Duration(milliseconds: 150));
      final dismissedDecoration =
          tester
                  .widget<DecoratedBox>(
                    find.byKey(const ValueKey('thread-message-target')),
                  )
                  .decoration
              as BoxDecoration;
      expect(dismissedDecoration.color, Colors.transparent);
    });

    testWidgets('does not replace a newer route after delayed hydration', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
      );
      final messagesNotifier = _FakeMessagesNotifier(const []);

      await tester.pumpWidget(
        _buildTestable(
          messages: const [],
          messagesNotifier: messagesNotifier,
          initialThreadRootId: threadIdRoot,
          initialThreadRouteBehavior:
              InitialThreadRouteBehavior.replaceCurrentRoute,
        ),
      );
      await tester.pumpAndSettle();

      final navigator = Navigator.of(
        tester.element(find.byType(ChannelDetailPage)),
      );
      messagesNotifier.setMessages([root]);
      navigator.push(
        MaterialPageRoute<void>(
          builder: (_) => const Scaffold(body: Text('New destination')),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('New destination'), findsOneWidget);
      expect(find.byType(ThreadDetailPage), findsNothing);
    });

    testWidgets('Activity reopens a thread draft after Back', (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(1100, 800);
      addTearDown(tester.view.reset);
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Draft thread root',
      );
      await tester.pumpWidget(
        _buildTestable(
          messages: [root],
          relaySessionNotifier: _ReconnectingRelaySession(
            initialStatus: SessionStatus.disconnected,
          ),
          threadReplies: const {threadIdRoot: []},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          home: const AdaptiveConversationDestination(child: ActivityPage()),
        ),
      );
      await tester.pumpAndSettle();
      final drafts = ProviderScope.containerOf(
        tester.element(find.byType(ActivityPage)),
      ).read(composeDraftsProvider.notifier);
      drafts.save(
        key: '$_channelId:$threadIdRoot',
        channelId: _channelId,
        threadHeadId: threadIdRoot,
        text: 'Retained thread draft',
      );
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('activity-type-menu')));
      await tester.pumpAndSettle();
      await tester.tap(
        find.ancestor(
          of: find.descendant(
            of: find.byKey(const ValueKey('activity-type-popover')),
            matching: find.text('Drafts'),
          ),
          matching: find.byWidgetPredicate(
            (widget) => widget is CheckedPopupMenuItem,
          ),
        ),
      );
      await tester.pumpAndSettle();
      final draftRow = find.byKey(
        ValueKey('draft-row-$_channelId:$threadIdRoot'),
      );
      for (var attempt = 0; attempt < 2; attempt++) {
        await tester.tap(draftRow);
        await tester.pumpAndSettle();
        expect(
          find.byType(ThreadDetailPage),
          findsOneWidget,
          reason:
              'Opening draft attempt $attempt must reach the thread composer',
        );
        expect(find.text('Retained thread draft'), findsNWidgets(2));
        Navigator.of(tester.element(find.byType(ThreadDetailPage))).pop();
        await tester.pumpAndSettle();
        expect(find.byType(ThreadDetailPage), findsNothing);
        expect(draftRow, findsOneWidget);
      }
      expect(tester.takeException(), isNull);
    });

    testWidgets('replaces a temporary channel route for an initial thread', (
      tester,
    ) async {
      final root = _textMsg(
        id: threadIdRoot,
        pubkey: 'alice',
        content: 'Thread root',
      );
      final target = _textMsg(
        id: 'target',
        pubkey: 'bob',
        content: 'Target reply',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final relaySession = _TrackingRelaySession();

      await tester.pumpWidget(
        _buildTestable(
          messages: [root, target],
          relaySessionNotifier: relaySession,
          threadReplies: {
            threadIdRoot: [target],
          },
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: Builder(
            builder: (context) => Scaffold(
              body: Center(
                child: TextButton(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ChannelDetailPage(
                        channel: _testChannel,
                        initialMessageId: 'target',
                        initialThreadRootId: threadIdRoot,
                        initialThreadRouteBehavior:
                            InitialThreadRouteBehavior.replaceCurrentRoute,
                      ),
                    ),
                  ),
                  child: const Text('Open activity thread'),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Open activity thread'));
      await tester.pumpAndSettle();

      expect(find.byType(ThreadDetailPage), findsOneWidget);
      expect(find.byType(ChannelDetailPage), findsNothing);
      expect(relaySession.visibleChannels, [_testChannel.id]);
      final navigator = Navigator.of(
        tester.element(find.byType(ThreadDetailPage)),
      );
      unawaited(
        navigator.push(
          MaterialPageRoute<void>(builder: (_) => const Text('Covering page')),
        ),
      );
      await tester.pumpAndSettle();
      expect(relaySession.visibleChannels, isEmpty);
      navigator.pop();
      await tester.pumpAndSettle();
      expect(relaySession.visibleChannels, [_testChannel.id]);

      await tester.pageBack();
      await tester.pumpAndSettle();

      expect(find.text('Open activity thread'), findsOneWidget);
      expect(find.byType(ChannelDetailPage), findsNothing);
      expect(relaySession.visibleChannels, isEmpty);
    });

    testWidgets('a covered page does not count as showing its chat', (
      tester,
    ) async {
      final relaySession = _TrackingRelaySession();
      await tester.pumpWidget(
        _buildTestable(messages: const [], relaySessionNotifier: relaySession),
      );
      await tester.pumpAndSettle();
      expect(relaySession.showsChannel(_testChannel.id), isTrue);

      // Channel details or a DM opened from a profile cover the chat.
      final navigator = Navigator.of(
        tester.element(find.byType(ChannelDetailPage)),
      );
      unawaited(
        navigator.push(
          MaterialPageRoute<void>(builder: (_) => const Text('Covering page')),
        ),
      );
      await tester.pumpAndSettle();
      expect(relaySession.showsChannel(_testChannel.id), isFalse);

      navigator.pop();
      await tester.pumpAndSettle();
      expect(relaySession.showsChannel(_testChannel.id), isTrue);
    });
  });

  group('Channel links', () {
    testWidgets('tapping a channel link opens that channel', (tester) async {
      final randomChannel = _channel(id: 'random-channel', name: 'random');
      final observer = _TestNavigatorObserver();

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'Take this to #random',
              createdAt: 1000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          channels: [_testChannel, randomChannel],
          navigatorObservers: [observer],
        ),
      );
      await tester.pumpAndSettle();
      final initialPushCount = observer.pushCount;

      await tester.tap(find.text('random'));
      await tester.pumpAndSettle();

      expect(observer.pushCount, initialPushCount + 1);
    });

    // A link can name a channel the loaded list lacks, such as an open
    // channel the user hasn't joined. It opens from the channel's own
    // metadata when the relay shares it, and otherwise says why it can't.
    for (final (name, metaVisibility, fail, toast) in [
      ('unjoined open channel opens', 'public', false, null),
      (
        'channel the relay withholds',
        null,
        false,
        'Conversation not found here',
      ),
      (
        'private channel stays closed',
        'private',
        false,
        'Conversation not found here',
      ),
      ('failed lookup', 'public', true, 'Could not open the conversation'),
    ]) {
      testWidgets('unlisted channel link: $name', (tester) async {
        final relay = _ChannelMetadataRelaySession(
          metas: [
            if (metaVisibility != null)
              _channelMetadataEvent(
                '8c1d2e3f-0000-4000-8000-00000000000a',
                'random',
                private: metaVisibility == 'private',
              ),
          ],
          fail: fail,
        );
        final observer = _TestNavigatorObserver();

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _textMsg(
                id: 'msg1',
                pubkey: 'alice',
                content:
                    '[#random](buzz://channel/8c1d2e3f-0000-4000-8000-00000000000a)',
                createdAt: 1000,
              ),
            ],
            users: {
              'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
            relaySessionNotifier: relay,
            navigatorObservers: [observer],
          ),
        );
        await tester.pumpAndSettle();

        final initialPushCount = observer.pushCount;
        await tester.tap(find.text('#random', findRichText: true));
        await tester.pump();
        // A second tap while the first is still resolving is ignored.
        await tester.tap(find.text('#random', findRichText: true));
        await tester.pump();
        expect(relay.metadataLookups, ['8c1d2e3f-0000-4000-8000-00000000000a']);

        relay.gate.complete();
        await tester.pump();
        await tester.pump();
        if (toast == null) {
          await tester.pumpAndSettle();
          expect(observer.pushCount, initialPushCount + 1);
          final opened = tester.widget<ChannelDetailPage>(
            find.byType(ChannelDetailPage).last,
          );
          expect(opened.channel.id, '8c1d2e3f-0000-4000-8000-00000000000a');
          expect(opened.channel.isMember, isFalse);
        } else {
          expect(find.text(toast), findsOneWidget);
          expect(observer.pushCount, initialPushCount);
          // The failed tap releases its lock, so tapping again retries.
          await tester.tap(find.text('#random', findRichText: true));
          await tester.pump();
          expect(relay.metadataLookups, hasLength(2));
        }
      });
    }

    testWidgets('a channel link lookup that settles after the user moved on '
        'opens nothing', (tester) async {
      final relay = _ChannelMetadataRelaySession(
        metas: [
          _channelMetadataEvent(
            _ChannelMetadataRelaySession.unlistedId,
            'random',
          ),
        ],
      );
      final observer = _TestNavigatorObserver();

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content:
                  '[#random](buzz://channel/${_ChannelMetadataRelaySession.unlistedId})',
              createdAt: 1000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          relaySessionNotifier: relay,
          navigatorObservers: [observer],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('#random', findRichText: true));
      await tester.pump();
      // The user opens something else while the lookup is pending.
      final page = find.byType(ChannelDetailPage);
      Navigator.of(tester.element(page)).push(
        MaterialPageRoute<void>(builder: (_) => const Text('somewhere else')),
      );
      await tester.pumpAndSettle();
      final pushCount = observer.pushCount;

      relay.gate.complete();
      await tester.pumpAndSettle();
      expect(observer.pushCount, pushCount);
      expect(find.text('somewhere else'), findsOneWidget);
    });

    // A tap whose lookup will be discarded must not block the next tap: one
    // made after a community switch away and back, or from another page after
    // the first page closed.
    for (final interruption in ['community switch', 'closed page']) {
      testWidgets('a channel link tap after a $interruption opens once', (
        tester,
      ) async {
        final relay = _ChannelMetadataRelaySession(
          metas: [
            _channelMetadataEvent(
              _ChannelMetadataRelaySession.unlistedId,
              'random',
            ),
          ],
        );
        final relayConfig = _SwitchableRelayConfigNotifier();
        final observer = _TestNavigatorObserver();
        final link = find.text('#random', findRichText: true);

        await tester.pumpWidget(
          _buildTestable(
            messages: [
              _textMsg(
                id: 'msg1',
                pubkey: 'alice',
                content:
                    '[#random](buzz://channel/${_ChannelMetadataRelaySession.unlistedId})',
                createdAt: 1000,
              ),
            ],
            users: {
              'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            },
            relaySessionNotifier: relay,
            relayConfigNotifier: relayConfig,
            navigatorObservers: [observer],
          ),
        );
        await tester.pumpAndSettle();

        final initialPushCount = observer.pushCount;
        var extraPushes = 0;
        if (interruption == 'community switch') {
          await tester.tap(link);
          await tester.pump();
          relayConfig.switchTo('https://other.example');
          await tester.pump();
          relayConfig.switchTo('https://relay.example');
          await tester.pump();
        } else {
          final page = find.byType(ChannelDetailPage);
          final channel = tester.widget<ChannelDetailPage>(page).channel;
          Navigator.of(tester.element(page)).push(
            MaterialPageRoute<void>(
              builder: (_) => ChannelDetailPage(channel: channel),
            ),
          );
          extraPushes = 1;
          await tester.pumpAndSettle();
          await tester.tap(link.last);
          await tester.pump();
          Navigator.of(
            tester.element(find.byType(ChannelDetailPage).last),
          ).pop();
          await tester.pumpAndSettle();
        }
        await tester.tap(link);
        await tester.pump();
        expect(relay.metadataLookups, [
          _ChannelMetadataRelaySession.unlistedId,
          _ChannelMetadataRelaySession.unlistedId,
        ]);

        relay.gate.complete();
        await tester.pumpAndSettle();
        // The discarded lookup opens nothing; the new tap opens once.
        expect(observer.pushCount, initialPushCount + extraPushes + 1);
      });
    }

    testWidgets('tapping a channel link inside a thread opens that channel', (
      tester,
    ) async {
      final randomChannel = _channel(id: 'random-channel', name: 'random');
      final observer = _TestNavigatorObserver();

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'msg1',
              pubkey: 'alice',
              content: 'Thread root #random',
              createdAt: 1000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          channels: [_testChannel, randomChannel],
          navigatorObservers: [observer],
        ),
      );
      await tester.pumpAndSettle();

      final threadMessages = formatTimeline([
        _textMsg(
          id: 'msg1',
          pubkey: 'alice',
          content: 'Thread root #random',
          createdAt: 1000,
        ),
      ]);
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadMessages.single,
            allMessages: threadMessages,
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      final initialPushCount = observer.pushCount;

      await tester.tap(find.text('random').last);
      await tester.pumpAndSettle();

      expect(observer.pushCount, initialPushCount + 1);
    });

    testWidgets('thread shows day dividers when replies cross days', (
      tester,
    ) async {
      final rootCreatedAt =
          DateTime(2025, 1, 1, 12).toUtc().millisecondsSinceEpoch ~/ 1000;
      final nextDayCreatedAt =
          DateTime(2025, 1, 2, 12).toUtc().millisecondsSinceEpoch ~/ 1000;
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: rootCreatedAt,
      );
      final replies = [
        _textMsg(
          id: 'reply-same-day',
          pubkey: 'bob',
          content: 'Same day',
          createdAt: rootCreatedAt + 60,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        ),
        _textMsg(
          id: 'reply-next-day',
          pubkey: 'bob',
          content: 'Next day',
          createdAt: nextDayCreatedAt,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdThreadDashRoot: replies},
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(DayDivider), findsNWidgets(2));
      expect(
        find.descendant(
          of: find.byType(DayDivider),
          matching: find.text(formatDayHeading(rootCreatedAt)),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: find.byType(DayDivider),
          matching: find.text(formatDayHeading(nextDayCreatedAt)),
        ),
        findsOneWidget,
      );
      // The list runs top-down (head first), so tail spacing lives on the list
      // and reply groups carry none.
      final threadList = tester.widget<ScrollablePositionedList>(
        find.byKey(const ValueKey('thread-message-list')),
      );
      expect(threadList.reverse, isFalse);
      final threadComposerDockHeight = tester
          .getSize(find.byKey(const ValueKey('thread-composer-dock')))
          .height;
      expect(threadList.padding!.bottom, Grid.xs + threadComposerDockHeight);
      final newestThreadGroup = tester.widget<Padding>(
        find.byKey(const ValueKey('thread-message-group-reply-next-day')),
      );
      expect(newestThreadGroup.padding, EdgeInsets.zero);

      // The head sits above its replies rather than jammed against the
      // composer, matching desktop's thread panel.
      final headY = tester
          .getTopLeft(
            find.byKey(
              const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
            ),
          )
          .dy;
      final oldestReplyY = tester
          .getTopLeft(
            find.byKey(const ValueKey('thread-message-group-reply-same-day')),
          )
          .dy;
      final newestReplyY = tester
          .getTopLeft(
            find.byKey(const ValueKey('thread-message-group-reply-next-day')),
          )
          .dy;
      expect(headY, lessThan(oldestReplyY));
      expect(oldestReplyY, lessThan(newestReplyY));
      final threadTimestamp = tester.widget<Text>(
        find.byKey(
          const ValueKey('thread-message-timestamp-$threadIdThreadDashRoot'),
        ),
      );
      expect(threadTimestamp.style?.fontSize, 12);
      expect(
        find.descendant(
          of: find.byKey(
            const ValueKey('thread-message-row-$threadIdThreadDashRoot'),
          ),
          matching: find.text('·'),
        ),
        findsNothing,
      );
    });

    testWidgets('thread pins and updates the active date while scrolling', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      int timestampForDay(int day, int minute) =>
          DateTime(2025, 1, day, 12, minute).toUtc().millisecondsSinceEpoch ~/
          1000;
      final rootEvent = _textMsg(
        id: threadIdStickyDashThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: timestampForDay(1, 0),
      );
      final replies = [
        for (var i = 0; i < 90; i++)
          _textMsg(
            id: 'sticky-reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: timestampForDay(1 + (i ~/ 30), i % 30),
            extraTags: const [
              ['e', threadIdStickyDashThreadDashRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdStickyDashThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      final listFinder = find.byKey(const ValueKey('thread-message-list'));
      final list = tester.widget<ScrollablePositionedList>(listFinder);
      list.itemScrollController!.jumpTo(index: 40);
      await tester.pumpAndSettle();

      final stickyHeader = find.byKey(
        const ValueKey('thread-sticky-date-header'),
      );
      final scaffold = tester.widget<FrostedScaffold>(
        find
            .ancestor(of: stickyHeader, matching: find.byType(FrostedScaffold))
            .first,
      );
      expect(scaffold.foreground, isNotNull);
      expect(
        find.descendant(
          of: find.byWidget(scaffold.foreground!),
          matching: stickyHeader,
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: find.byWidget(scaffold.body),
          matching: stickyHeader,
        ),
        findsNothing,
      );

      expect(
        find.descendant(
          of: stickyHeader,
          matching: find.text(formatDayHeading(timestampForDay(2, 0))),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: stickyHeader,
          matching: find.byType(BackdropFilter),
        ),
        findsOneWidget,
      );

      final floatingOpacity = find
          .descendant(of: stickyHeader, matching: find.byType(AnimatedOpacity))
          .first;
      expect(tester.widget<AnimatedOpacity>(floatingOpacity).opacity, 0);
      await tester.drag(listFinder, const Offset(0, -60));
      await tester.pump();
      expect(tester.widget<AnimatedOpacity>(floatingOpacity).opacity, 1);
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 1));
      expect(tester.widget<AnimatedOpacity>(floatingOpacity).opacity, 0);

      // Returning to the head must restore the in-flow date after idle,
      // even though the date index still identifies it as the active day.
      list.itemScrollController!.jumpTo(index: 0);
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 1));
      await tester.pumpAndSettle();
      final inlineDate = find
          .byKey(
            ValueKey('channel-day-divider-opacity-${timestampForDay(1, 0)}'),
          )
          .last;
      expect(tester.widget<AnimatedOpacity>(inlineDate).opacity, 1);
      final inlineSemantics = tester.widget<ExcludeSemantics>(
        find
            .ancestor(of: inlineDate, matching: find.byType(ExcludeSemantics))
            .first,
      );
      expect(inlineSemantics.excluding, isFalse);

      list.itemScrollController!.jumpTo(index: 70);
      await tester.pumpAndSettle();
      expect(
        find.descendant(
          of: stickyHeader,
          matching: find.text(formatDayHeading(timestampForDay(3, 0))),
        ),
        findsOneWidget,
      );
    });

    testWidgets('thread keeps its tail above a growing composer dock', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 20; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
            initialMessageId: 'reply-19',
          ),
        ),
      );
      await tester.pumpAndSettle();

      final dock = find.byKey(const ValueKey('thread-composer-dock'));
      final latestReply = find.byKey(
        const ValueKey('thread-message-group-reply-19'),
      );
      final composerSurface = find.byKey(const ValueKey('composer-surface'));
      final compactDockHeight = tester.getSize(dock).height;
      expect(latestReply, findsOneWidget);
      expect(
        tester.getBottomLeft(latestReply).dy,
        lessThanOrEqualTo(tester.getTopLeft(composerSurface).dy),
      );

      await tester.tap(find.text('Reply in thread…').hitTestable());
      await tester.pumpAndSettle();

      await tester.enterText(find.byType(TextField), 'one\ntwo\nthree');
      await tester.pumpAndSettle();
      expect(tester.getSize(dock).height, greaterThan(compactDockHeight));
      expect(latestReply, findsOneWidget);
      expect(
        tester.getBottomLeft(latestReply).dy,
        lessThanOrEqualTo(tester.getTopLeft(composerSurface).dy),
      );

      // The dock size change above is separate from the later Scaffold
      // viewport resize caused by the keyboard. Keep following the tail after
      // that metrics change too.
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      addTearDown(tester.view.reset);
      await tester.pump();
      await tester.pump(androidImeMetricsSettleDelay);
      await tester.pump();

      expect(
        tester.getBottomLeft(latestReply).dy,
        lessThanOrEqualTo(tester.getTopLeft(composerSurface).dy),
      );
      expect(
        tester
            .state<ScrollableState>(
              find
                  .descendant(
                    of: find.byKey(const ValueKey('thread-message-list')),
                    matching: find.byType(Scrollable),
                  )
                  .first,
            )
            .position
            .isScrollingNotifier
            .value,
        isFalse,
        reason: 'Keyboard layout correction must not start a scroll animation.',
      );
    });

    testWidgets('short thread keeps its head stable when the keyboard opens', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);

      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'A short thread',
        createdAt: 1000,
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: const {threadIdThreadDashRoot: []},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      final head = find.byKey(
        const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
      );
      final initialHeadY = tester.getTopLeft(head).dy;
      expect(initialHeadY, lessThan(300));

      await tester.tap(find.text('Reply in thread…').hitTestable());
      await tester.pumpAndSettle();
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      await tester.pump();
      await tester.pump(androidImeMetricsSettleDelay);
      await tester.pump();

      expect(
        tester.getTopLeft(head).dy,
        closeTo(initialHeadY, 1),
        reason: 'A fully visible short thread should remain head-anchored.',
      );
    });

    testWidgets(
      'iOS thread keeps Latest hidden through composer and keyboard frames',
      (tester) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        try {
          final rootEvent = _textMsg(
            id: threadIdThreadDashRoot,
            pubkey: 'alice',
            content: 'A short thread',
            createdAt: 1000,
          );
          final replies = [
            for (var i = 0; i < 6; i++)
              _textMsg(
                id: 'reply-$i',
                pubkey: i.isEven ? 'alice' : 'bob',
                content: i.isEven ? 'hello' : 'testing',
                createdAt: 1100 + i,
                extraTags: const [
                  ['e', threadIdThreadDashRoot, '', 'reply'],
                ],
              ),
          ];

          await tester.pumpWidget(
            _buildTestable(
              messages: [rootEvent],
              threadReplies: {threadIdThreadDashRoot: replies},
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
                'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
              },
            ),
          );
          await tester.pumpAndSettle();

          final threadHead = formatTimeline([rootEvent]).single;
          Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
            MaterialPageRoute<void>(
              builder: (_) => ThreadDetailPage(
                threadHead: threadHead,
                allMessages: [threadHead],
                channelId: _channelId,
                currentPubkey: 'self',
                isMember: true,
                isArchived: false,
              ),
            ),
          );
          await tester.pumpAndSettle();

          expect(
            find.byKey(const ValueKey('thread-jump-to-latest')),
            findsNothing,
          );

          await tester.tap(find.text('Reply in thread…').hitTestable());
          for (var frame = 0; frame < 15; frame += 1) {
            await tester.pump(const Duration(milliseconds: 16));
            expect(
              find.byKey(const ValueKey('thread-jump-to-latest')),
              findsNothing,
              reason:
                  'Composer expansion must not expose Latest while followed '
                  'tail geometry catches up.',
            );
          }

          for (final inset in const [80.0, 160.0, 240.0, 300.0]) {
            tester.view.viewInsets = FakeViewPadding(bottom: inset);
            await tester.pump(const Duration(milliseconds: 16));
            expect(
              find.byKey(const ValueKey('thread-jump-to-latest')),
              findsNothing,
              reason:
                  'IME inset frames must not expose Latest while the composer '
                  'is following the thread tail.',
            );
          }
          await tester.pumpAndSettle();
        } finally {
          debugDefaultTargetPlatformOverride = previousPlatform;
        }
      },
    );

    for (final replyCount in [0, 1]) {
      testWidgets(
        'cached writable $replyCount-reply thread defers dock correction until measured',
        (tester) async {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          addTearDown(tester.view.reset);
          final rootEvent = _textMsg(
            id: threadIdThreadDashRoot,
            pubkey: 'alice',
            content: 'Short root',
            createdAt: 1000,
          );
          final replies = [
            if (replyCount == 1)
              _textMsg(
                id: 'reply-0',
                pubkey: 'bob',
                content: 'Short reply',
                createdAt: 1100,
                extraTags: const [
                  ['e', threadIdThreadDashRoot, '', 'reply'],
                ],
              ),
          ];
          await tester.pumpWidget(
            _buildTestable(
              messages: [rootEvent],
              threadReplies: {threadIdThreadDashRoot: replies},
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
                'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
              },
            ),
          );
          await tester.pumpAndSettle();
          final routeMessages = formatTimeline([rootEvent, ...replies]);
          Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
            MaterialPageRoute<void>(
              builder: (_) => ThreadDetailPage(
                threadHead: routeMessages.first,
                allMessages: routeMessages,
                channelId: _channelId,
                currentPubkey: 'self',
                isMember: true,
                isArchived: false,
              ),
            ),
          );

          await tester.pump();
          expect(tester.takeException(), isNull);
          final earlyDock = tester.widget<ComposerDockSizeReporter>(
            find.byType(ComposerDockSizeReporter).last,
          );

          await tester.pumpAndSettle();
          expect(tester.takeException(), isNull);
          earlyDock.onHeightChanged(200);
          await tester.pumpAndSettle();
          expect(tester.takeException(), isNull);
          final composerSurface = find.byKey(
            const ValueKey('composer-surface'),
          );
          final tail = find.byKey(
            ValueKey(
              replyCount == 0
                  ? 'thread-message-group-$threadIdThreadDashRoot'
                  : 'thread-message-group-reply-0',
            ),
          );
          expect(tail, findsOneWidget);
          expect(
            tester.getTopLeft(tail).dy,
            greaterThanOrEqualTo(frostedAppBarHeight(tester.element(tail))),
          );
          expect(
            tester.getBottomLeft(tail).dy,
            lessThanOrEqualTo(tester.getTopLeft(composerSurface).dy),
          );
        },
      );
    }

    testWidgets(
      'cached initial thread settles between the app bar and measured composer',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: i == 29
                  ? List.filled(27, 'Tall reply').join('\n')
                  : 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            threadReplies: {threadIdThreadDashRoot: replies},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final latestReply = find.byKey(
          const ValueKey('thread-message-group-reply-29'),
        );
        final latestRect = tester.getRect(latestReply);
        final context = tester.element(latestReply);
        final composerTop = tester
            .getTopLeft(find.byKey(const ValueKey('composer-surface')))
            .dy;
        expect(
          latestRect.top,
          greaterThanOrEqualTo(frostedAppBarHeight(context)),
        );
        expect(latestRect.bottom, lessThanOrEqualTo(composerTop));
      },
    );

    testWidgets('read-only cached thread still settles on its tail', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 30; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: false,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      final latestReply = find.byKey(
        const ValueKey('thread-message-group-reply-29'),
      );
      expect(latestReply, findsOneWidget);
      expect(
        tester.getTopLeft(latestReply).dy,
        greaterThanOrEqualTo(frostedAppBarHeight(tester.element(latestReply))),
      );
    });

    testWidgets(
      'user drag abandons pending hydration settle until returning to tail',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 35; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final completer = Completer<List<NostrEvent>>();

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final provisional = formatTimeline([rootEvent, ...replies.take(30)]);
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: provisional.first,
              allMessages: provisional,
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final list = find.byKey(const ValueKey('thread-message-list'));
        await tester.drag(list, const Offset(0, -100));
        await tester.pumpAndSettle();
        final anchor = find.byKey(
          const ValueKey('thread-message-group-reply-10'),
        );
        final anchorTop = tester.getTopLeft(anchor).dy;

        completer.complete(replies);
        await tester.pumpAndSettle();

        expect(anchor, findsOneWidget);
        expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-34')),
          findsNothing,
        );

        for (var i = 0; i < 20; i++) {
          await tester.drag(list, const Offset(0, -100));
          await tester.pumpAndSettle();
        }
        final latestReply = find.byKey(
          const ValueKey('thread-message-group-reply-34'),
        );
        expect(latestReply, findsOneWidget);

        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        expect(
          tester.getBottomLeft(latestReply).dy,
          lessThanOrEqualTo(
            tester
                .getTopLeft(find.byKey(const ValueKey('composer-surface')))
                .dy,
          ),
        );
      },
    );

    testWidgets('active drag cancels a queued hydrated deep-link jump', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 35; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      final completer = Completer<List<NostrEvent>>();

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final provisional = formatTimeline([rootEvent, ...replies.take(30)]);
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: provisional.first,
            allMessages: provisional,
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
            initialMessageId: 'reply-5',
          ),
        ),
      );
      await tester.pumpAndSettle();

      final anchor = find.byKey(
        const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
      );
      final anchorTop = tester.getTopLeft(anchor).dy;
      completer.complete(replies);
      await tester.pump();

      // Authoritative hydration has queued the deep-link jump. A primary drag
      // takes ownership before the shared deferred-intent boundary executes it.
      tester
          .widget<KeyboardDismissOnDrag>(find.byType(KeyboardDismissOnDrag))
          .onUserScrollStart!();
      await tester.pumpAndSettle();

      expect(anchor, findsOneWidget);
      expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
    });

    testWidgets('user drag invalidates an already queued hydration settle', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 35; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      final completer = Completer<List<NostrEvent>>();

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final provisional = formatTimeline([rootEvent, ...replies.take(30)]);
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: provisional.first,
            allMessages: provisional,
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      final anchor = find.byKey(
        const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
      );
      final anchorTop = tester.getTopLeft(anchor).dy;
      completer.complete(replies);
      await tester.pump();

      // Hydration has scheduled the settle's second post-frame callback. A
      // drag starts before another frame can run it.
      tester
          .widget<KeyboardDismissOnDrag>(find.byType(KeyboardDismissOnDrag))
          .onUserScrollStart!();
      await tester.pumpAndSettle();

      expect(anchor, findsOneWidget);
      expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
      expect(
        find.byKey(const ValueKey('thread-message-group-reply-34')),
        findsNothing,
      );
    });

    testWidgets(
      'keyboard-open initial hydration settles within the list viewport',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: i == 29
                  ? List.filled(12, 'Tall reply').join('\n')
                  : 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final completer = Completer<List<NostrEvent>>();

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.text('Reply in thread…').hitTestable());
        await tester.pumpAndSettle();
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        final list = find.byKey(const ValueKey('thread-message-list'));
        final listHeight = tester.getSize(list).height;
        final mediaQueryHeight = MediaQuery.sizeOf(tester.element(list)).height;
        expect(
          listHeight,
          closeTo(mediaQueryHeight, 0.5),
          reason: 'Android keeps the thread viewport fixed behind the IME.',
        );

        completer.complete(replies);
        await tester.pumpAndSettle();

        final latestReply = find.byKey(
          const ValueKey('thread-message-group-reply-29'),
        );
        final latestRect = tester.getRect(latestReply);
        final context = tester.element(latestReply);
        final composerTop = tester
            .getTopLeft(find.byKey(const ValueKey('composer-surface')))
            .dy;
        expect(
          latestRect.top,
          greaterThanOrEqualTo(frostedAppBarHeight(context)),
        );
        expect(latestRect.bottom, lessThanOrEqualTo(composerTop));
      },
    );

    testWidgets('short initial thread hydration remains top-anchored', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      try {
        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          _textMsg(
            id: 'reply-1',
            pubkey: 'bob',
            content: 'First reply',
            createdAt: 1100,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
          _textMsg(
            id: 'reply-2',
            pubkey: 'bob',
            content: 'Second reply',
            createdAt: 1101,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
        ];
        final completer = Completer<List<NostrEvent>>();

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final headFinder = find.byKey(
          const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
        );
        final initialHeadY = tester.getTopLeft(headFinder).dy;
        const latestButton = ValueKey('thread-jump-to-latest');
        expect(find.byKey(latestButton), findsNothing);

        completer.complete(replies);
        await tester.pump();
        for (var frame = 0; frame < 8; frame++) {
          expect(
            find.byKey(latestButton),
            findsNothing,
            reason:
                'Ordinary thread entry must not expose Latest on frame $frame.',
          );
          await tester.pump();
        }
        await tester.pumpAndSettle();

        expect(headFinder, findsOneWidget);
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-2')),
          findsOneWidget,
        );
        expect(tester.getTopLeft(headFinder).dy, closeTo(initialHeadY, 0.5));
        expect(find.byKey(latestButton), findsNothing);
      } finally {
        debugDefaultTargetPlatformOverride = previousPlatform;
      }
    });

    testWidgets(
      'slow initial hydration requests the frame that settles the latest reply',
      (tester) async {
        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final completer = Completer<List<NostrEvent>>();

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        completer.complete(replies);
        await tester.pump();
        expect(tester.binding.hasScheduledFrame, isTrue);
        await tester.pumpAndSettle();

        expect(
          find
              .byKey(
                const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
              )
              .hitTestable(),
          findsNothing,
        );
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-29')),
          findsOneWidget,
        );
      },
    );

    testWidgets(
      'initial thread hydration settles on the latest reply after pagination',
      (tester) async {
        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final completer = Completer<List<NostrEvent>>();
        final messagesNotifier = _FakeMessagesNotifier([rootEvent]);

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            messagesNotifier: messagesNotifier,
            pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(
            const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
          ),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
        );

        completer.complete(replies);
        await tester.pump();
        final latestLiveReply = _textMsg(
          id: 'reply-live',
          pubkey: 'bob',
          content: List.filled(10, 'Tall live reply').join('\n'),
          createdAt: 1200,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        );
        messagesNotifier.setMessages([rootEvent, latestLiveReply]);
        await tester.pumpAndSettle();

        expect(
          find
              .byKey(
                const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
              )
              .hitTestable(),
          findsNothing,
        );
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-live')),
          findsOneWidget,
        );
        final listRect = tester.getRect(
          find.byKey(const ValueKey('thread-message-list')),
        );
        final latestReply = find.byKey(
          const ValueKey('thread-message-group-reply-live'),
        );
        final latestRect = tester.getRect(latestReply);
        final composerTop = tester
            .getTopLeft(find.byKey(const ValueKey('composer-surface')))
            .dy;
        expect(latestRect.bottom, lessThanOrEqualTo(composerTop));
        expect(latestRect.bottom, greaterThan(listRect.center.dy));
      },
    );

    testWidgets(
      'active primary drag rejects queued remote and local reply tail work',
      (tester) async {
        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final messagesNotifier = _FakeMessagesNotifier([rootEvent]);
        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            messagesNotifier: messagesNotifier,
            threadReplies: {threadIdThreadDashRoot: replies},
          ),
        );
        await tester.pumpAndSettle();
        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();
        final lifecycle = tester.widget<KeyboardDismissOnDrag>(
          find.byType(KeyboardDismissOnDrag),
        );
        lifecycle.onUserScrollStart!();
        final anchor = find.byKey(
          const ValueKey('thread-message-group-reply-20'),
        );
        final anchorTop = tester.getTopLeft(anchor).dy;
        final remoteReply = _textMsg(
          id: 'reply-remote',
          pubkey: 'bob',
          content: 'Remote',
          createdAt: 1200,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        );
        messagesNotifier.setMessages([rootEvent, remoteReply]);
        await tester.pumpAndSettle();
        expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
        final localReply = _textMsg(
          id: 'reply-local',
          pubkey: 'self',
          content: 'Local',
          createdAt: 1201,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        );
        messagesNotifier.setMessages([rootEvent, remoteReply, localReply]);
        await tester.pumpAndSettle();
        expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
        lifecycle.onUserScrollEnd!();
      },
    );

    testWidgets('idle detached local reply retains force-visible behavior', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 30; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier([rootEvent]);
      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          messagesNotifier: messagesNotifier,
          threadReplies: {threadIdThreadDashRoot: replies},
        ),
      );
      await tester.pumpAndSettle();
      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      final list = find.byKey(const ValueKey('thread-message-list'));
      for (var i = 0; i < 4; i++) {
        await tester.drag(list, const Offset(0, 100));
        await tester.pumpAndSettle();
      }
      final localReply = _textMsg(
        id: 'reply-local',
        pubkey: 'self',
        content: 'Local',
        createdAt: 1200,
        extraTags: const [
          ['e', threadIdThreadDashRoot, '', 'reply'],
        ],
      );
      messagesNotifier.setMessages([rootEvent, localReply]);
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('thread-message-group-reply-local')),
        findsOneWidget,
      );

      final laterRemoteReplies = [
        for (var i = 0; i < 10; i++)
          _textMsg(
            id: 'reply-after-local-$i',
            pubkey: 'bob',
            content: List.filled(8, 'Tall remote reply $i').join('\n'),
            createdAt: 1300 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      messagesNotifier.setMessages([
        rootEvent,
        localReply,
        ...laterRemoteReplies,
      ]);
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('thread-message-group-reply-after-local-9')),
        findsOneWidget,
      );
    });

    testWidgets(
      'short followed thread stays top-anchored after viewport resize',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 3; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            threadReplies: {threadIdThreadDashRoot: replies},
          ),
        );
        await tester.pumpAndSettle();
        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: false,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final head = find.byKey(
          const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
        );
        final latest = find.byKey(
          const ValueKey('thread-message-group-reply-2'),
        );
        final initialHeadTop = tester.getTopLeft(head).dy;

        tester.view.viewInsets = const FakeViewPadding(bottom: 100);
        await tester.pumpAndSettle();

        expect(latest, findsOneWidget);
        expect(tester.getTopLeft(head).dy, closeTo(initialHeadTop, 0.5));
      },
    );

    for (final layout in <({String name, bool isMember, bool isArchived})>[
      (name: 'non-member', isMember: false, isArchived: false),
      (name: 'archived', isMember: true, isArchived: true),
      (name: 'writable member', isMember: true, isArchived: false),
    ]) {
      for (final tail in <({String name, bool isLong})>[
        (name: 'short', isLong: false),
        (name: 'long', isLong: true),
      ]) {
        testWidgets(
          '${layout.name} typing transitions preserve a followed ${tail.name} tail',
          (tester) async {
            tester.view.physicalSize = const Size(400, 800);
            tester.view.devicePixelRatio = 1;
            addTearDown(tester.view.reset);
            final rootEvent = _textMsg(
              id: threadIdThreadDashRoot,
              pubkey: 'alice',
              content: 'Root',
              createdAt: 1000,
            );
            final replyCount = tail.isLong ? 30 : 6;
            final replies = [
              for (var i = 0; i < replyCount; i++)
                _textMsg(
                  id: 'reply-$i',
                  pubkey: 'bob',
                  content: i == replyCount - 1 && tail.isLong
                      ? List.filled(8, 'Tall latest reply').join('\n')
                      : 'Reply $i',
                  createdAt: 1100 + i,
                  extraTags: const [
                    ['e', threadIdThreadDashRoot, '', 'reply'],
                  ],
                ),
            ];
            final typingNotifier = _FakeTypingNotifier(const []);
            await tester.pumpWidget(
              _buildTestable(
                messages: [rootEvent],
                typingNotifier: typingNotifier,
                threadReplies: {threadIdThreadDashRoot: replies},
                disableAnimations: true,
              ),
            );
            await tester.pumpAndSettle();
            final threadHead = formatTimeline([rootEvent]).single;
            Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
              MaterialPageRoute<void>(
                builder: (_) => ThreadDetailPage(
                  threadHead: threadHead,
                  allMessages: [threadHead],
                  channelId: _channelId,
                  currentPubkey: 'self',
                  isMember: layout.isMember,
                  isArchived: layout.isArchived,
                ),
              ),
            );
            await tester.pumpAndSettle();
            final latest = find.byKey(
              ValueKey('thread-message-group-reply-${replyCount - 1}'),
            );
            final head = find.byKey(
              const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
            );
            final initialHeadTop = tail.isLong
                ? null
                : tester.getTopLeft(head).dy;
            final list = find.byKey(const ValueKey('thread-message-list'));
            final initialHeight = tester.getSize(list).height;
            void expectTailWithinList() {
              final latestRect = tester.getRect(latest);
              final listRect = tester.getRect(list);
              expect(
                latestRect.top,
                greaterThanOrEqualTo(
                  frostedAppBarHeight(tester.element(latest)),
                ),
              );
              if (tail.isLong) {
                expect(latestRect.bottom, lessThanOrEqualTo(listRect.bottom));
              }
            }

            expectTailWithinList();
            typingNotifier.setEntries(const [
              TypingEntry(
                pubkey: 'bob',
                threadHeadId: threadIdThreadDashRoot,
                expiresAtMs: 9999999999999,
              ),
            ]);
            await tester.pumpAndSettle();
            expectTailWithinList();
            if (initialHeadTop != null) {
              expect(tester.getTopLeft(head).dy, closeTo(initialHeadTop, 0.5));
            }
            expect(tester.getSize(list).height, closeTo(initialHeight, 0.5));
            expect(
              find.byKey(const ValueKey('typing-avatar-cluster')),
              layout.isMember && !layout.isArchived
                  ? findsOneWidget
                  : findsNothing,
            );
            typingNotifier.setEntries(const []);
            await tester.pumpAndSettle();
            expectTailWithinList();
            if (initialHeadTop != null) {
              expect(tester.getTopLeft(head).dy, closeTo(initialHeadTop, 0.5));
            }
            expect(tester.getSize(list).height, closeTo(initialHeight, 0.5));
          },
        );
      }

      testWidgets(
        '${layout.name} typing transitions preserve a detached anchor',
        (tester) async {
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          addTearDown(tester.view.reset);
          final rootEvent = _textMsg(
            id: threadIdThreadDashRoot,
            pubkey: 'alice',
            content: 'Root',
            createdAt: 1000,
          );
          final replies = [
            for (var i = 0; i < 30; i++)
              _textMsg(
                id: 'reply-$i',
                pubkey: 'bob',
                content: 'Reply $i',
                createdAt: 1100 + i,
                extraTags: const [
                  ['e', threadIdThreadDashRoot, '', 'reply'],
                ],
              ),
          ];
          final typingNotifier = _FakeTypingNotifier(const []);
          await tester.pumpWidget(
            _buildTestable(
              messages: [rootEvent],
              typingNotifier: typingNotifier,
              threadReplies: {threadIdThreadDashRoot: replies},
              disableAnimations: true,
            ),
          );
          await tester.pumpAndSettle();
          final threadHead = formatTimeline([rootEvent]).single;
          Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
            MaterialPageRoute<void>(
              builder: (_) => ThreadDetailPage(
                threadHead: threadHead,
                allMessages: [threadHead],
                channelId: _channelId,
                currentPubkey: 'self',
                isMember: layout.isMember,
                isArchived: layout.isArchived,
              ),
            ),
          );
          await tester.pumpAndSettle();
          final list = find.byKey(const ValueKey('thread-message-list'));
          for (var i = 0; i < 4; i++) {
            await tester.drag(list, const Offset(0, 100));
            await tester.pumpAndSettle();
          }
          final listRect = tester.getRect(list);
          final anchor =
              [
                for (var i = 0; i < replies.length; i++)
                  find.byKey(ValueKey('thread-message-group-reply-$i')),
              ].firstWhere(
                (candidate) =>
                    candidate.evaluate().length == 1 &&
                    listRect.overlaps(tester.getRect(candidate)),
              );
          final anchorTop = tester.getTopLeft(anchor).dy;
          typingNotifier.setEntries(const [
            TypingEntry(
              pubkey: 'bob',
              threadHeadId: threadIdThreadDashRoot,
              expiresAtMs: 9999999999999,
            ),
          ]);
          await tester.pumpAndSettle();
          expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
          typingNotifier.setEntries(const []);
          await tester.pumpAndSettle();
          expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
        },
      );
    }

    for (final layout in [
      (name: 'non-member', isMember: false, isArchived: false),
      (name: 'archived', isMember: true, isArchived: true),
    ]) {
      testWidgets('${layout.name} no-dock tail resumes full-viewport follow', (
        tester,
      ) async {
        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final messagesNotifier = _FakeMessagesNotifier([rootEvent]);
        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            messagesNotifier: messagesNotifier,
            threadReplies: {threadIdThreadDashRoot: replies},
          ),
        );
        await tester.pumpAndSettle();
        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: layout.isMember,
              isArchived: layout.isArchived,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final lifecycle = tester.widget<KeyboardDismissOnDrag>(
          find.byType(KeyboardDismissOnDrag),
        );
        lifecycle.onUserScrollStart!();
        lifecycle.onUserScrollEnd!();
        await tester.pumpAndSettle();
        messagesNotifier.setMessages([
          rootEvent,
          _textMsg(
            id: 'reply-remote',
            pubkey: 'bob',
            content: 'Remote tail',
            createdAt: 9999,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
        ]);
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('thread-message-group-reply-remote')),
          findsOneWidget,
        );
      });
    }

    testWidgets(
      'composer-covered tail remains detached after drag-end settlement',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final messagesNotifier = _FakeMessagesNotifier([rootEvent]);
        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            messagesNotifier: messagesNotifier,
            threadReplies: {threadIdThreadDashRoot: replies},
          ),
        );
        await tester.pumpAndSettle();
        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final list = find.byKey(const ValueKey('thread-message-list'));
        final latest = find.byKey(
          const ValueKey('thread-message-group-reply-29'),
        );
        final composer = find.byKey(const ValueKey('composer-surface'));
        // Clear the gesture arena's touch slop so this represents a deliberate
        // tail-detaching drag rather than a long-press hold with small motion.
        // The compact composer now rests lower, so use enough drag distance to
        // keep the final reply beneath its top edge for this covered-tail case.
        await tester.drag(list, const Offset(0, 56));
        await tester.pumpAndSettle();
        expect(
          tester.getBottomLeft(latest).dy,
          greaterThan(tester.getTopLeft(composer).dy),
        );
        expect(
          tester.getBottomLeft(latest).dy,
          lessThanOrEqualTo(tester.getBottomLeft(list).dy),
        );
        final visibleBeforeRemote = tester
            .widgetList<Widget>(
              find.byWidgetPredicate(
                (widget) =>
                    widget.key is ValueKey<String> &&
                    (widget.key! as ValueKey<String>).value.startsWith(
                      'thread-message-group-',
                    ),
              ),
            )
            .map((widget) => widget.key)
            .toSet();
        final anchorKey = visibleBeforeRemote.firstWhere(
          (key) => key != latest.evaluate().single.widget.key,
        );
        final anchor = find.byKey(anchorKey!);
        final detachedTop = tester.getTopLeft(anchor).dy;

        messagesNotifier.setMessages([
          rootEvent,
          _textMsg(
            id: 'reply-remote',
            pubkey: 'bob',
            content: 'Remote tail',
            createdAt: 9999,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
        ]);
        await tester.pumpAndSettle();
        expect(
          tester
              .widgetList<Widget>(
                find.byWidgetPredicate(
                  (widget) => visibleBeforeRemote.contains(widget.key),
                ),
              )
              .map((widget) => widget.key),
          isNotEmpty,
        );
        expect(tester.getTopLeft(anchor).dy, closeTo(detachedTop, 0.5));

        await tester.tap(find.text('Reply in thread…').hitTestable());
        await tester.pumpAndSettle();
        expect(tester.getTopLeft(anchor).dy, closeTo(detachedTop, 0.5));

        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();
        expect(tester.getTopLeft(anchor).dy, closeTo(detachedTop, 0.5));
      },
    );

    testWidgets('invalid writable dock geometry cannot resume tail follow', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 30; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier([rootEvent]);
      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          messagesNotifier: messagesNotifier,
          threadReplies: {threadIdThreadDashRoot: replies},
        ),
      );
      await tester.pumpAndSettle();
      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      tester
          .widget<ComposerDockSizeReporter>(
            find.byType(ComposerDockSizeReporter).last,
          )
          .onHeightChanged(0);
      await tester.pumpAndSettle();
      final lifecycle = tester.widget<KeyboardDismissOnDrag>(
        find.byType(KeyboardDismissOnDrag),
      );
      lifecycle.onUserScrollStart!();
      lifecycle.onUserScrollEnd!();
      await tester.pumpAndSettle();
      final anchor = find.byKey(
        const ValueKey('thread-message-group-reply-29'),
      );
      final anchorTop = tester.getTopLeft(anchor).dy;

      messagesNotifier.setMessages([
        rootEvent,
        _textMsg(
          id: 'reply-remote',
          pubkey: 'bob',
          content: 'Remote tail',
          createdAt: 9999,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        ),
      ]);
      await tester.pumpAndSettle();

      expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
    });

    testWidgets('new drag invalidates deferred drag-end resumption', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 30; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      final messagesNotifier = _FakeMessagesNotifier([rootEvent]);
      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          messagesNotifier: messagesNotifier,
          threadReplies: {threadIdThreadDashRoot: replies},
        ),
      );
      await tester.pumpAndSettle();
      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      var lifecycle = tester.widget<KeyboardDismissOnDrag>(
        find.byType(KeyboardDismissOnDrag),
      );
      lifecycle.onUserScrollStart!();
      lifecycle.onUserScrollEnd!();
      await tester.pump();
      lifecycle = tester.widget<KeyboardDismissOnDrag>(
        find.byType(KeyboardDismissOnDrag),
      );
      lifecycle.onUserScrollStart!();
      await tester.pumpAndSettle();
      final anchor = find.byKey(
        const ValueKey('thread-message-group-reply-29'),
      );
      final anchorTop = tester.getTopLeft(anchor).dy;

      messagesNotifier.setMessages([
        rootEvent,
        _textMsg(
          id: 'reply-remote',
          pubkey: 'bob',
          content: 'Remote tail',
          createdAt: 9999,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        ),
      ]);
      await tester.pumpAndSettle();

      expect(tester.getTopLeft(anchor).dy, closeTo(anchorTop, 0.5));
      tester
          .widget<KeyboardDismissOnDrag>(find.byType(KeyboardDismissOnDrag))
          .onUserScrollEnd!();
    });

    testWidgets(
      'dragging away opts out, then returning to the tail resumes keyboard realignment',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            threadReplies: {threadIdThreadDashRoot: replies},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final list = find.byKey(const ValueKey('thread-message-list'));
        for (var i = 0; i < 4; i++) {
          await tester.drag(list, const Offset(0, 100));
          await tester.pumpAndSettle();
        }
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsOneWidget,
          reason: 'Browsing away from the tail should offer Latest.',
        );
        final visibleBeforeResize = tester
            .widgetList<Widget>(
              find.byWidgetPredicate(
                (widget) =>
                    widget.key is ValueKey<String> &&
                    (widget.key! as ValueKey<String>).value.startsWith(
                      'thread-message-group-',
                    ),
              ),
            )
            .map((widget) => widget.key)
            .toSet();

        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('thread-message-group-reply-29')),
          findsNothing,
        );
        expect(
          tester
              .widgetList<Widget>(
                find.byWidgetPredicate(
                  (widget) => visibleBeforeResize.contains(widget.key),
                ),
              )
              .map((widget) => widget.key),
          isNotEmpty,
        );

        // Return the viewport to its original geometry while opt-out remains
        // active. This must not itself pull the list back to the tail.
        tester.view.viewInsets = FakeViewPadding.zero;
        await tester.pumpAndSettle();

        // Returning to the tail is a deliberate choice to resume following.
        // Only the scroll-end callback may clear the opt-out state, so this
        // reverse drag must complete before geometry changes re-align the tail.
        for (var i = 0; i < 12; i++) {
          await tester.drag(list, const Offset(0, -100));
          await tester.pumpAndSettle();
        }
        final latestReply = find.byKey(
          const ValueKey('thread-message-group-reply-29'),
        );
        expect(latestReply, findsOneWidget);

        final composerSurface = find.byKey(const ValueKey('composer-surface'));
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        expect(
          tester.getBottomLeft(latestReply).dy,
          lessThanOrEqualTo(tester.getTopLeft(composerSurface).dy),
        );
      },
    );

    testWidgets(
      'deep-link stays put through passive resize until composer focus follows tail',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final completer = Completer<List<NostrEvent>>();

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            pendingThreadReplies: {threadIdThreadDashRoot: completer.future},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        final provisionalTarget = formatTimeline([replies[5]]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead, provisionalTarget],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
              initialMessageId: 'reply-5',
            ),
          ),
        );
        await tester.pumpAndSettle();

        completer.complete(replies);
        await tester.pumpAndSettle();

        final target = find.byKey(
          const ValueKey('thread-message-group-reply-5'),
        );
        expect(target, findsOneWidget);
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsOneWidget,
        );

        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        expect(target, findsOneWidget);

        await tester.tap(find.text('Reply in thread…').hitTestable());
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('thread-message-group-reply-29')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
        );
      },
    );

    testWidgets('iOS composer focus and Latest fully reveal the final reply', (
      tester,
    ) async {
      final previousPlatform = debugDefaultTargetPlatformOverride;
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = previousPlatform);
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      tester.view.viewPadding = const FakeViewPadding(bottom: 20);
      addTearDown(tester.view.reset);

      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 30; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Reply in thread…').hitTestable());
      await tester.pumpAndSettle();
      tester.view.viewInsets = const FakeViewPadding(bottom: 300);
      await tester.pumpAndSettle();

      final latestReply = find.byKey(
        const ValueKey('thread-message-group-reply-29'),
      );
      final composerSurface = find.byKey(const ValueKey('composer-surface'));
      final focusedReplyBottom = tester.getBottomLeft(latestReply).dy;
      final composerTop = tester.getTopLeft(composerSurface).dy;

      final list = find.byKey(const ValueKey('thread-message-list'));
      final listElement = tester.element(list);
      ScrollStartNotification(
        metrics: FixedScrollMetrics(
          minScrollExtent: 0,
          maxScrollExtent: 100,
          pixels: 0,
          viewportDimension: 100,
          axisDirection: AxisDirection.down,
          devicePixelRatio: 1,
        ),
        context: listElement,
        dragDetails: DragStartDetails(),
      ).dispatch(listElement);
      tester
          .widget<ScrollablePositionedList>(list)
          .itemScrollController!
          .jumpTo(index: 5);
      await tester.pumpAndSettle();
      final latestButton = find.byKey(const ValueKey('thread-jump-to-latest'));
      expect(
        latestReply,
        findsNothing,
        reason: 'Detaching from the tail should unmount the final reply.',
      );
      final latestButtonWasVisible = latestButton.evaluate().length == 1;
      final nativeView = tester.widget<UiKitView>(
        find.byKey(const ValueKey('thread-jump-to-latest-ios-glass')),
      );
      nativeView.onPlatformViewCreated!(42);
      await tester.pump();
      const nativeChannel = MethodChannel('buzz/jump_to_latest_glass/42');
      await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
        nativeChannel.name,
        nativeChannel.codec.encodeMethodCall(const MethodCall('pressed')),
        (_) {},
      );
      await tester.pumpAndSettle();
      final latestReplyBottom = tester.getBottomLeft(latestReply).dy;
      debugDefaultTargetPlatformOverride = previousPlatform;

      expect(
        focusedReplyBottom,
        lessThanOrEqualTo(composerTop),
        reason: 'Focusing the composer must retain the final reply above it.',
      );
      expect(latestButtonWasVisible, isTrue);
      expect(
        latestReplyBottom,
        lessThanOrEqualTo(composerTop),
        reason: 'Latest must reveal the final reply above the iOS composer.',
      );
    });

    for (final platform in [TargetPlatform.android, TargetPlatform.iOS]) {
      testWidgets(
        'thread composer focus returns to the tail on ${platform.name}',
        (tester) async {
          final previousPlatform = debugDefaultTargetPlatformOverride;
          debugDefaultTargetPlatformOverride = platform;
          tester.view.physicalSize = const Size(400, 800);
          tester.view.devicePixelRatio = 1;
          tester.view.viewPadding = const FakeViewPadding(bottom: 20);
          addTearDown(tester.view.reset);

          final rootEvent = _textMsg(
            id: threadIdThreadDashRoot,
            pubkey: 'alice',
            content: 'Thread root',
            createdAt: 1000,
          );
          final replies = [
            for (var i = 0; i < 30; i++)
              _textMsg(
                id: 'reply-$i',
                pubkey: 'bob',
                content: 'Reply $i',
                createdAt: 1100 + i,
                extraTags: const [
                  ['e', threadIdThreadDashRoot, '', 'reply'],
                ],
              ),
          ];

          await tester.pumpWidget(
            _buildTestable(
              messages: [rootEvent],
              threadReplies: {threadIdThreadDashRoot: replies},
              users: const {
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
                'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
              },
            ),
          );
          await tester.pumpAndSettle();

          final threadHead = formatTimeline([rootEvent]).single;
          Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
            MaterialPageRoute<void>(
              builder: (_) => ThreadDetailPage(
                threadHead: threadHead,
                allMessages: [threadHead],
                channelId: _channelId,
                currentPubkey: 'self',
                isMember: true,
                isArchived: false,
                initialMessageId: 'reply-5',
              ),
            ),
          );
          await tester.pumpAndSettle();
          expect(
            find.byKey(const ValueKey('thread-jump-to-latest')),
            findsOneWidget,
          );

          await tester.tap(find.text('Reply in thread…').hitTestable());
          await tester.pump();
          tester.view.viewInsets = const FakeViewPadding(bottom: 300);
          await tester.pump();
          if (platform == TargetPlatform.android) {
            await tester.pump(androidImeMetricsSettleDelay);
          }
          await tester.pumpAndSettle();

          final latestReply = find.byKey(
            const ValueKey('thread-message-group-reply-29'),
          );
          final composerSurface = find.byKey(
            const ValueKey('composer-surface'),
          );
          final focusNode = tester
              .widget<TextField>(find.byType(TextField))
              .focusNode!;
          final latestReplyBottom = tester.getBottomLeft(latestReply).dy;
          final composerTop = tester.getTopLeft(composerSurface).dy;
          final latestButtonIsVisible = find
              .byKey(const ValueKey('thread-jump-to-latest'))
              .evaluate()
              .isNotEmpty;
          debugDefaultTargetPlatformOverride = previousPlatform;

          expect(focusNode.hasFocus, isTrue);
          expect(latestReplyBottom, lessThanOrEqualTo(composerTop));
          expect(latestButtonIsVisible, isFalse);
        },
      );
    }

    testWidgets(
      'thread shows Latest after composer tail correction exhausts and focus leaves',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            threadReplies: {threadIdThreadDashRoot: replies},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
            home: ThreadDetailPage(
              threadHead: formatTimeline([rootEvent]).single,
              allMessages: formatTimeline([rootEvent, replies[5]]),
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
              initialMessageId: 'reply-5',
              jumpThreadTailForTesting: () => true,
            ),
          ),
        );
        await tester.pumpAndSettle();

        const latestButton = ValueKey('thread-jump-to-latest');
        expect(find.byKey(latestButton), findsOneWidget);

        await tester.tap(find.text('Reply in thread…').hitTestable());
        await tester.pump();
        for (var frame = 0; frame < 10; frame++) {
          await tester.pump();
        }

        final focusNode = tester
            .widget<TextField>(find.byType(TextField))
            .focusNode!;
        expect(focusNode.hasFocus, isTrue);
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-29')),
          findsNothing,
          reason: 'The lazy tail must remain unlaid after bounded correction.',
        );

        focusNode.unfocus();
        await tester.pumpAndSettle();

        expect(focusNode.hasFocus, isFalse);
        expect(find.byKey(latestButton), findsOneWidget);
      },
    );

    // A targeted entry can also hydrate in two steps: the route's snapshot
    // of the target, then the relay's full thread, which may include the
    // reader's own earlier replies.
    for (final (initialMessageId, delayedHydration) in [
      (null, false),
      ('reply-5', false),
      ('reply-5', true),
    ]) {
      testWidgets('a sent reply stays above the composer as it grows in '
          '(target: $initialMessageId, delayed: $delayedHydration)', (
        tester,
      ) async {
        final previousPlatform = debugDefaultTargetPlatformOverride;
        debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
        addTearDown(
          () => debugDefaultTargetPlatformOverride = previousPlatform,
        );
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        tester.view.viewPadding = const FakeViewPadding(bottom: 20);
        addTearDown(tester.view.reset);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: delayedHydration && i.isEven ? 'self' : 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];

        final hydration = Completer<List<NostrEvent>>();
        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            threadReplies: delayedHydration
                ? const {}
                : {threadIdThreadDashRoot: replies},
            threadReplyLoaders: delayedHydration
                ? {threadIdThreadDashRoot: () => hydration.future}
                : const {},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        final target = formatTimeline([
          rootEvent,
          replies[5],
        ]).where((message) => message.id == 'reply-5');
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead, if (delayedHydration) ...target],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
              // Inbox, push and link entries open at an older target and must
              // still bring the reader's own reply into view.
              initialMessageId: initialMessageId,
            ),
          ),
        );
        await tester.pumpAndSettle();
        if (delayedHydration) {
          hydration.complete(replies);
          await tester.pumpAndSettle();
        }
        if (initialMessageId != null) {
          expect(
            find.text('Reply 5').hitTestable(),
            findsOneWidget,
            reason: 'The target jump must reveal the hydrated list.',
          );
        }
        // Readers scroll a little before replying, which detaches tail follow
        // so focusing the composer no longer snaps to the tail by itself.
        await tester.drag(
          find.byType(ScrollablePositionedList),
          const Offset(0, 80),
        );
        await tester.pumpAndSettle();
        if (initialMessageId != null) {
          expect(find.text('Reply 5'), findsOneWidget);
        }
        await tester.tap(find.text('Reply in thread…').hitTestable());
        await tester.pumpAndSettle();
        tester.view.viewInsets = const FakeViewPadding(bottom: 300);
        await tester.pumpAndSettle();

        // Production adds a signed reply this way before the relay answers, and
        // its row then grows to full height over the entrance transition.
        final container = ProviderScope.containerOf(
          tester.element(find.byType(ThreadDetailPage)),
        );
        final sent = _textMsg(
          id: 'sent-reply',
          pubkey: 'self',
          content: 'A sent reply\nwith a second line\nand a third line',
          createdAt: 1200,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        );
        container
            .read(localMessageSendAnimationProvider(_channelId).notifier)
            .mark(sent.id);
        container
            .read(
              threadLocalRepliesProvider(
                const ThreadRepliesArgs(
                  channelId: _channelId,
                  rootId: threadIdThreadDashRoot,
                ),
              ).notifier,
            )
            .add(sent);
        await tester.pumpAndSettle();
        debugDefaultTargetPlatformOverride = previousPlatform;

        final sentReply = find.byKey(
          const ValueKey('thread-message-group-sent-reply'),
        );
        final composerTop = tester
            .getTopLeft(find.byKey(const ValueKey('composer-surface')))
            .dy;
        expect(
          tester.getBottomLeft(sentReply).dy,
          lessThanOrEqualTo(composerTop),
          reason: 'The fully grown reply must not end under the composer.',
        );
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
        );
      });
    }

    testWidgets('thread hides initial tail placement until it is settled', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: formatTimeline([rootEvent]).single,
            allMessages: formatTimeline([rootEvent, ...replies]),
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pump();
      await tester.pump();

      final gate = find.byKey(const ValueKey('thread-initial-viewport-gate'));
      expect(tester.widget<Opacity>(gate).opacity, 0);

      final list = find.byKey(const ValueKey('thread-message-list'));
      final scrollable = tester.state<ScrollableState>(
        find.descendant(of: list, matching: find.byType(Scrollable)).first,
      );
      expect(scrollable.position.isScrollingNotifier.value, isFalse);

      await tester.pumpAndSettle();

      expect(tester.widget<Opacity>(gate).opacity, 1);
      final latestReply = find.byKey(
        const ValueKey('thread-message-group-reply-39'),
      );
      expect(
        tester.getTopLeft(latestReply).dy,
        greaterThanOrEqualTo(frostedAppBarHeight(tester.element(latestReply))),
      );
      expect(
        tester.getTopLeft(latestReply).dy,
        lessThan(
          tester.getTopLeft(find.byKey(const ValueKey('composer-surface'))).dy,
        ),
      );
    });

    testWidgets('thread Latest reaches the tail after inbox hydration', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 40; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: 'Reply $i',
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];
      final authoritativeReplies = Completer<List<NostrEvent>>();

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          pendingThreadReplies: {
            threadIdThreadDashRoot: authoritativeReplies.future,
          },
          localThreadReplies: {threadIdThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: ThreadDetailPage(
            threadHead: formatTimeline([rootEvent]).single,
            allMessages: formatTimeline([rootEvent, replies[5]]),
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
            initialMessageId: 'reply-5',
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(
        tester
            .widget<Opacity>(
              find.byKey(const ValueKey('thread-initial-viewport-gate')),
            )
            .opacity,
        1,
        reason:
            'Pending local replies must not make an in-flight relay query '
            'look hydrated and blank the route snapshot.',
      );
      expect(
        find.byKey(const ValueKey('thread-message-group-reply-5')),
        findsOneWidget,
      );

      authoritativeReplies.complete(replies);
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('thread-jump-to-latest')),
        findsOneWidget,
      );
      await tester.tap(find.byKey(const ValueKey('thread-jump-to-latest')));
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('thread-message-group-reply-39')),
        findsOneWidget,
      );
      final composerTop = tester
          .getTopLeft(find.byKey(const ValueKey('composer-surface')))
          .dy;
      expect(
        tester.getTopLeft(find.byKey(const ValueKey('thread-tail-anchor'))).dy,
        lessThanOrEqualTo(composerTop),
        reason: 'Latest must place the actual thread tail above the composer.',
      );
      expect(
        tester.getTopLeft(find.byKey(const ValueKey('thread-tail-anchor'))).dy,
        lessThanOrEqualTo(composerTop),
        reason: 'The hydrated Inbox thread must remain at its actual tail.',
      );
      expect(find.byKey(const ValueKey('thread-jump-to-latest')), findsNothing);
    });

    test('thread tail ignores oscillating item positions at exact extent', () {
      for (final tailItemIsVisible in [true, false, false, true, false]) {
        expect(
          threadTailIsAtEffectiveEnd(
            tailIsLaidOut: true,
            tailIsVisible: tailItemIsVisible,
            extentAfter: 0,
          ),
          isTrue,
        );
      }
      expect(
        threadTailIsAtEffectiveEnd(
          tailIsLaidOut: true,
          tailIsVisible: false,
          extentAfter: 1,
        ),
        isFalse,
      );
      expect(
        threadTailIsAtEffectiveEnd(
          tailIsLaidOut: false,
          tailIsVisible: false,
          extentAfter: 0,
        ),
        isFalse,
        reason: 'A not-yet-laid-out lazy tail cannot trust stale extent.',
      );
    });

    testWidgets('thread Latest settles across expanding lazy scroll extents', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final replies = [
        for (var i = 0; i < 160; i++)
          _textMsg(
            id: 'reply-$i',
            pubkey: 'bob',
            content: [
              'Reply $i',
              ...List.filled(
                1 + (i ~/ 6),
                'Variable-height reply line for lazy layout.',
              ),
            ].join('\n'),
            createdAt: 1100 + i,
            extraTags: const [
              ['e', threadIdThreadDashRoot, '', 'reply'],
            ],
          ),
      ];

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          threadReplies: {threadIdThreadDashRoot: replies},
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
          home: ThreadDetailPage(
            threadHead: formatTimeline([rootEvent]).single,
            allMessages: formatTimeline([rootEvent, replies[5]]),
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
            initialMessageId: 'reply-5',
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('thread-message-group-reply-5')),
        findsOneWidget,
      );
      const latestButton = ValueKey('thread-jump-to-latest');
      expect(find.byKey(latestButton), findsOneWidget);
      final scrollable = tester.state<ScrollableState>(
        find
            .descendant(
              of: find.byKey(const ValueKey('thread-message-list')),
              matching: find.byType(Scrollable),
            )
            .first,
      );
      final initialMaxScrollExtent = scrollable.position.maxScrollExtent;

      await tester.tap(find.byKey(latestButton));
      await tester.pumpAndSettle();

      expect(
        scrollable.position.maxScrollExtent,
        greaterThan(initialMaxScrollExtent),
        reason:
            'The fixture must exercise a lazy extent that expands after '
            'Latest starts.',
      );
      expect(
        find.byKey(const ValueKey('thread-message-group-reply-159')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('thread-jump-to-latest-hidden')),
        findsOneWidget,
        reason:
            'Latest must keep correcting after the lazy extent expands '
            'beyond the first three layout frames.',
      );
    });

    testWidgets(
      'thread shows Latest after browsing history and returns to tail',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 30; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: 'Reply $i',
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            threadReplies: {threadIdThreadDashRoot: replies},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final list = find.byKey(const ValueKey('thread-message-list'));
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-29')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
        );

        final landingScrollable = tester.state<ScrollableState>(
          find.descendant(of: list, matching: find.byType(Scrollable)).first,
        );
        landingScrollable.position.jumpTo(
          landingScrollable.position.maxScrollExtent - 24,
        );
        await tester.pump();
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
          reason:
              'A stale landing measurement must not expose Latest before the '
              'user explicitly browses history.',
        );

        await tester.drag(list, const Offset(0, 500));
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsOneWidget,
        );
        expect(
          tester.getSize(find.byKey(const ValueKey('thread-jump-to-latest'))),
          const Size.square(Grid.xl),
        );
        expect(
          tester.getSize(
            find.byKey(const ValueKey('thread-jump-to-latest-surface')),
          ),
          const Size.square(Grid.lg),
        );
        expect(
          find.descendant(
            of: find.byKey(const ValueKey('thread-jump-to-latest')),
            matching: find.byIcon(BuzzIcons.arrowDown),
          ),
          findsOneWidget,
        );
        expect(find.text('Latest'), findsNothing);
        final threadLatestSwitcher = tester.widget<AnimatedSwitcher>(
          find.byKey(const ValueKey('thread-jump-to-latest-switcher')),
        );
        expect(
          threadLatestSwitcher.duration,
          const Duration(milliseconds: 180),
        );
        expect(
          threadLatestSwitcher.reverseDuration,
          const Duration(milliseconds: 160),
        );

        final threadScrollable = tester.state<ScrollableState>(
          find.descendant(of: list, matching: find.byType(Scrollable)).first,
        );
        final startPixels = threadScrollable.position.pixels;
        final targetPixels = threadScrollable.position.maxScrollExtent;
        await tester.tap(find.byKey(const ValueKey('thread-jump-to-latest')));
        await tester.pump();

        expect(
          find.byKey(const ValueKey('thread-jump-to-latest-hidden')),
          findsOneWidget,
          reason:
              'Latest should leave immediately once its navigation starts, '
              'rather than lingering over the thread at the tail.',
        );

        expect(
          find.descendant(of: list, matching: find.byType(Scrollable)),
          findsOneWidget,
          reason:
              'Latest must move the active thread scroll position directly; '
              'a second transitional list produces the visible bounce.',
        );

        expect(
          threadScrollable.position.isScrollingNotifier.value,
          isTrue,
          reason: 'Latest should use the same visible glide as the channel.',
        );
        await tester.pump(const Duration(milliseconds: 110));
        expect(threadScrollable.position.pixels, greaterThan(startPixels));
        expect(threadScrollable.position.pixels, lessThan(targetPixels));
        expect(threadScrollable.position.isScrollingNotifier.value, isTrue);
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('thread-message-group-reply-29')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
        );
        final settledTailY = tester
            .getTopLeft(find.byKey(const ValueKey('thread-tail-anchor')))
            .dy;
        await tester.pump(const Duration(milliseconds: 250));
        expect(
          tester
              .getTopLeft(find.byKey(const ValueKey('thread-tail-anchor')))
              .dy,
          closeTo(settledTailY, 0.5),
          reason: 'Latest must not be followed by a corrective rebound.',
        );
      },
    );

    testWidgets(
      'a newly sent reply keeps Latest visible until the lazy tail settles',
      (tester) async {
        tester.view.physicalSize = const Size(400, 800);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final rootEvent = _textMsg(
          id: threadIdThreadDashRoot,
          pubkey: 'alice',
          content: 'Thread root',
          createdAt: 1000,
        );
        final replies = [
          for (var i = 0; i < 160; i++)
            _textMsg(
              id: 'reply-$i',
              pubkey: 'bob',
              content: [
                'Reply $i',
                ...List.filled(
                  1 + (i ~/ 6),
                  'Variable-height reply line for lazy layout.',
                ),
              ].join('\n'),
              createdAt: 1100 + i,
              extraTags: const [
                ['e', threadIdThreadDashRoot, '', 'reply'],
              ],
            ),
        ];
        final messagesNotifier = _FakeMessagesNotifier([rootEvent]);

        await tester.pumpWidget(
          _buildTestable(
            messages: [rootEvent],
            messagesNotifier: messagesNotifier,
            threadReplies: {threadIdThreadDashRoot: replies},
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
              'self': UserProfile(pubkey: 'self', displayName: 'Me'),
            },
          ),
        );
        await tester.pumpAndSettle();

        final threadHead = formatTimeline([rootEvent]).single;
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => ThreadDetailPage(
              threadHead: threadHead,
              allMessages: [threadHead],
              channelId: _channelId,
              currentPubkey: 'self',
              isMember: true,
              isArchived: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        final list = find.byKey(const ValueKey('thread-message-list'));
        final positionedList = tester.widget<ScrollablePositionedList>(list);
        final threadScrollable = tester.state<ScrollableState>(
          find.descendant(of: list, matching: find.byType(Scrollable)).first,
        );
        positionedList.itemScrollController!.jumpTo(index: 5);
        await tester.pumpAndSettle();
        await tester.drag(list, const Offset(0, 20));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-159')),
          findsNothing,
        );
        final initialMaxScrollExtent =
            threadScrollable.position.maxScrollExtent;
        final localReply = _textMsg(
          id: 'reply-local',
          pubkey: 'self',
          content: 'My new reply\n${List.filled(30, 'Final line').join('\n')}',
          createdAt: 2000,
          extraTags: const [
            ['e', threadIdThreadDashRoot, '', 'reply'],
          ],
        );

        messagesNotifier.setMessages([rootEvent, localReply]);
        await tester.pump();
        await tester.pump();

        expect(
          find.byKey(const ValueKey('thread-jump-to-latest-hidden')),
          findsNothing,
          reason:
              'Automatic correction must not hide Latest before the lazy '
              'tail is actually visible.',
        );

        await tester.pumpAndSettle();

        expect(
          threadScrollable.position.maxScrollExtent,
          greaterThan(initialMaxScrollExtent),
          reason:
              'The fixture must expand the lazy extent after automatic '
              'correction starts.',
        );
        expect(
          find.byKey(const ValueKey('thread-message-group-reply-local')),
          findsOneWidget,
        );
        expect(
          threadScrollable.position.isScrollingNotifier.value,
          isFalse,
          reason: 'Reply-driven tail correction must be instant.',
        );
        expect(
          find.byKey(const ValueKey('thread-jump-to-latest')),
          findsNothing,
        );
      },
    );

    testWidgets('a reaction landing while the thread is open shows up there', (
      tester,
    ) async {
      // The thread's own relay query is one-shot and asks only for content
      // kinds, so it can never carry a reaction that arrives afterwards. Until
      // the live channel events were folded in, the pill (and its burst) only
      // appeared after leaving the thread and coming back, which refetched.
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final reply = _textMsg(
        id: 'reply-1',
        pubkey: 'bob',
        content: 'A reply',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdThreadDashRoot, '', 'reply'],
        ],
      );
      final messagesNotifier = _FakeMessagesNotifier([rootEvent]);

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          messagesNotifier: messagesNotifier,
          threadReplies: {
            threadIdThreadDashRoot: [reply],
          },
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('combined-reaction-tray')),
        findsNothing,
      );

      // The reaction arrives over the channel socket, as it does on device.
      messagesNotifier.setMessages([
        rootEvent,
        _reaction(id: 'reaction-1', targetId: 'reply-1'),
      ]);
      await tester.pumpAndSettle();

      // Still on the thread route — no pop needed for the pill to appear.
      expect(find.byType(ThreadDetailPage), findsOneWidget);
      expect(
        find.byKey(const ValueKey('combined-reaction-tray')),
        findsOneWidget,
      );
    });

    testWidgets('a live deletion does not restore the routed thread head', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final reply = _textMsg(
        id: 'reply-1',
        pubkey: 'bob',
        content: 'A reply',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdThreadDashRoot, '', 'reply'],
        ],
      );
      final messagesNotifier = _FakeMessagesNotifier([rootEvent]);

      await tester.pumpWidget(
        _buildTestable(
          messages: [rootEvent],
          messagesNotifier: messagesNotifier,
          threadReplies: {
            threadIdThreadDashRoot: [reply],
          },
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('Thread root'), findsOneWidget);

      messagesNotifier.setMessages([
        rootEvent,
        _deletion(id: 'delete-root', targetIds: [threadIdThreadDashRoot]),
      ]);
      await tester.pumpAndSettle();

      expect(find.text('Thread root'), findsNothing);
      expect(
        find.byKey(const ValueKey('thread-message-deleted')),
        findsOneWidget,
      );
      expect(find.text('This message was deleted'), findsOneWidget);
    });

    testWidgets('thread replies earn the + only once they carry a reaction', (
      tester,
    ) async {
      final rootEvent = _textMsg(
        id: threadIdThreadDashRoot,
        pubkey: 'alice',
        content: 'Thread root',
        createdAt: 1000,
      );
      final bareReply = _textMsg(
        id: 'reply-bare',
        pubkey: 'bob',
        content: 'No reactions here',
        createdAt: 1100,
        extraTags: const [
          ['e', threadIdThreadDashRoot, '', 'reply'],
        ],
      );
      final reactedReply = _textMsg(
        id: 'reply-reacted',
        pubkey: 'bob',
        content: 'This one has a reaction',
        createdAt: 1200,
        extraTags: const [
          ['e', threadIdThreadDashRoot, '', 'reply'],
        ],
      );

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            rootEvent,
            _reaction(id: 'reaction-1', targetId: 'reply-reacted'),
          ],
          threadReplies: {
            threadIdThreadDashRoot: [bareReply, reactedReply],
          },
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
            'bob': const UserProfile(pubkey: 'bob', displayName: 'Bob'),
          },
        ),
      );
      await tester.pumpAndSettle();

      final threadHead = formatTimeline([rootEvent]).single;
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
        MaterialPageRoute<void>(
          builder: (_) => ThreadDetailPage(
            threadHead: threadHead,
            allMessages: [threadHead],
            channelId: _channelId,
            currentPubkey: 'self',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();

      // The head keeps a standing +; the bare reply gets none, so a thread
      // reads quietly. Reacted replies open details, whose first control adds emoji.
      expect(find.byKey(const ValueKey('add-reaction-pill')), findsOneWidget);
      final headRow = find.descendant(
        of: find.byKey(
          const ValueKey('thread-message-group-$threadIdThreadDashRoot'),
        ),
        matching: find.byKey(const ValueKey('add-reaction-pill')),
      );
      expect(headRow, findsOneWidget);
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('thread-message-group-reply-bare')),
          matching: find.byKey(const ValueKey('add-reaction-pill')),
        ),
        findsNothing,
      );
      expect(
        find.descendant(
          of: find.byKey(const ValueKey('thread-message-group-reply-reacted')),
          matching: find.byKey(const ValueKey('combined-reaction-tray')),
        ),
        findsOneWidget,
      );
    });
  });
}

Channel _channel({required String id, required String name}) => Channel(
  id: id,
  name: name,
  channelType: 'stream',
  visibility: 'open',
  description: '$name discussion',
  createdBy: 'abc123',
  createdAt: DateTime(2025),
  memberCount: 3,
  isMember: true,
);

class _FakeThreadLocalRepliesNotifier extends ThreadLocalRepliesNotifier {
  final List<NostrEvent> _replies;

  _FakeThreadLocalRepliesNotifier(super.args, this._replies);

  @override
  List<NostrEvent> build() => _replies;
}

class _FakeMessagesNotifier extends ChannelMessagesNotifier {
  List<NostrEvent> _messages;
  bool _hasLoadedMessages;
  bool _historyCompleted;
  @override
  bool historyRefreshFailed = false;
  final List<List<NostrEvent>> _olderPages;
  bool failOlderFetch;

  /// Makes [fetchOlder] throw, as a legacy history request can.
  bool throwOlderFetch = false;
  final Map<String, ChannelWindowThreadSummary> summaries;
  final loadedEventIds = <String>{};
  final hintedEventIds = <String>{};
  @override
  Future<void> loadEventsById(
    Iterable<String> eventIds, {
    Iterable<NostrEvent> hints = const [],
  }) async {
    loadedEventIds.addAll(eventIds);
    hintedEventIds.addAll(hints.map((event) => event.id));
    await super.loadEventsById(eventIds, hints: hints);
  }

  int fetchOlderCalls = 0;

  /// Deep-link targets above unloaded history while older pages remain.
  Set<String> detachedTargets = {};

  @override
  bool isDetachedTarget(String eventId) =>
      _olderPages.isNotEmpty && detachedTargets.contains(eventId);

  /// Stands in for a reconnect's re-read that has not landed yet.
  bool catchingUp = false;

  @override
  bool get isCatchingUp => catchingUp;

  void finishCatchingUp() {
    catchingUp = false;
    state = AsyncData([..._messages]);
  }

  _FakeMessagesNotifier(
    this._messages, {
    String channelId = _channelId,
    bool hasLoadedMessages = true,
    List<List<NostrEvent>> olderPages = const [],
    this.failOlderFetch = false,
    this.summaries = const {},
  }) : _hasLoadedMessages = hasLoadedMessages,
       _historyCompleted = hasLoadedMessages,
       _olderPages = [...olderPages],
       super(channelId);

  @override
  AsyncValue<List<NostrEvent>> build() => AsyncData(_messages);

  @override
  void retryHistoryRefresh() {
    historyRefreshFailed = false;
    super.retryHistoryRefresh();
  }

  @override
  bool get hasLoadedMessages => _hasLoadedMessages;

  @override
  bool get hasLoadedHistory => _historyCompleted;

  @override
  Map<String, ChannelWindowThreadSummary> get threadSummaries => summaries;

  @override
  bool get reachedOldest => _olderPages.isEmpty && !failOlderFetch;

  /// Holds each older page until completed, when set.
  Completer<void>? olderGate;

  @override
  Future<bool> fetchOlder() async {
    fetchOlderCalls += 1;
    await olderGate?.future;
    if (throwOlderFetch) throw StateError('offline');
    if (failOlderFetch || _olderPages.isEmpty) return false;
    _messages = [..._olderPages.removeAt(0), ..._messages]
      ..sort((a, b) => a.createdAt.compareTo(b.createdAt));
    state = AsyncData(_messages);
    return true;
  }

  void setMessages(List<NostrEvent> messages, {bool historyCompleted = true}) {
    _messages = messages;
    _hasLoadedMessages = true;
    _historyCompleted = historyCompleted;
    state = AsyncData(messages);
  }
}

/// Lets the rows settle while an older fetch is in flight, then lets it finish,
/// so nothing but the fetch's own completion can rebuild the list afterwards.
Future<void> _settleThenFinishFetch(WidgetTester tester) async {
  await tester.pumpAndSettle();
  await tester.pump(_SilentOldestMessagesNotifier.fetchDelay);
  await tester.pumpAndSettle();
}

/// Each older fetch takes a while, then finds the oldest page without
/// publishing anything, like a window whose cursor has run out.
class _SilentOldestMessagesNotifier extends _FakeMessagesNotifier {
  _SilentOldestMessagesNotifier(super.messages);

  static const fetchDelay = Duration(seconds: 5);
  bool _reachedOldest = false;

  @override
  bool get reachedOldest => _reachedOldest;

  @override
  Future<bool> fetchOlder() async {
    fetchOlderCalls += 1;
    await Future<void>.delayed(fetchDelay);
    _reachedOldest = true;
    return false;
  }

  void reconnect(List<NostrEvent> messages) {
    _reachedOldest = false;
    setMessages(messages);
  }
}

/// Counts loads; each settles after mount, like the real network load.
class _RetryCountingMessagesNotifier extends ChannelMessagesNotifier {
  _RetryCountingMessagesNotifier(this.nextResult) : super(_channelId);

  AsyncValue<List<NostrEvent>> Function() nextResult;
  int loads = 0;

  @override
  AsyncValue<List<NostrEvent>> build() {
    loads++;
    final result = nextResult();
    if (result is AsyncLoading) return result;
    Future(() => state = result);
    return const AsyncLoading();
  }
}

class _ErrorMessagesNotifier extends ChannelMessagesNotifier {
  _ErrorMessagesNotifier() : super(_channelId);

  @override
  AsyncValue<List<NostrEvent>> build() =>
      AsyncError('Connection failed', StackTrace.current);
}

class _TestAppLifecycleNotifier extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;

  void setLifecycle(AppLifecycleState value) => state = value;
}

class _TrackingRelaySession extends RelaySessionNotifier {
  final visibleChannels = <String>[];

  @override
  SessionState build() =>
      const SessionState(status: SessionStatus.disconnected);

  @override
  void Function() registerVisibleChannel(String channelId) {
    final release = super.registerVisibleChannel(channelId);
    visibleChannels.add(channelId);
    var released = false;
    return () {
      if (released) return;
      released = true;
      visibleChannels.remove(channelId);
      release();
    };
  }
}

class _VoiceDmRelaySession extends _IdentityUpdateRelaySession {
  final List<int> publishedKinds = [];
  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async {
    publishedKinds.add(event.kind);
    return event;
  }
}

class _ReconnectingRelaySession extends RelaySessionNotifier {
  final SessionStatus initialStatus;
  void setReconnecting() =>
      state = const SessionState(status: SessionStatus.reconnecting);
  _ReconnectingRelaySession({
    this.initialStatus = SessionStatus.reconnecting,
    this.huddleCreatePublishGate,
    this.huddleEndPublishGate,
  });

  final Future<void>? huddleCreatePublishGate;
  final Future<void>? huddleEndPublishGate;
  final huddleCreatePublishStarted = Completer<void>();
  final huddleEndPublishStarted = Completer<void>();
  final List<int> publishedKinds = [];
  int lifecycleReads = 0;

  @override
  SessionState build() => SessionState(status: initialStatus);

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filter.kinds.contains(EventKind.huddleStarted)) lifecycleReads++;
    return [];
  }

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async {
    publishedKinds.add(event.kind);
    if (event.kind == 9007) {
      if (huddleCreatePublishGate case final gate?) {
        if (!huddleCreatePublishStarted.isCompleted) {
          huddleCreatePublishStarted.complete();
        }
        await gate;
      }
    }
    if (event.kind == EventKind.huddleEnded) {
      if (huddleEndPublishGate case final gate?) {
        if (!huddleEndPublishStarted.isCompleted) {
          huddleEndPublishStarted.complete();
        }
        await gate;
      }
    }
    return event;
  }

  void connect() {
    state = const SessionState(status: SessionStatus.connected);
  }
}

/// Serves kind:0 profiles for identity-link lookups, or fails them while
/// [offline], recording each requested key.
class _LinkedProfileSession extends _IdentityUpdateRelaySession {
  _LinkedProfileSession(this.names);

  final Map<String, String> names;
  bool offline = false;
  final List<String> requested = [];

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filter.kinds.length != 1 || filter.kinds.single != 0) {
      return super.fetchHistory(filter, timeout: timeout);
    }
    final authors = filter.authors ?? const <String>[];
    requested.addAll(authors);
    if (offline) throw StateError('offline');
    return [
      for (final key in authors)
        if (names[key] case final name?)
          NostrEvent(
            id: 'profile-$key',
            pubkey: key,
            createdAt: 2,
            kind: 0,
            tags: const [],
            content: jsonEncode({'name': name}),
            sig: 'sig',
          ),
    ];
  }
}

class _LinkedProfileConfig extends RelayConfigNotifier {
  @override
  RelayConfig build() => RelayConfig(
    baseUrl: 'https://relay.example',
    nsec: nostr.Nip19.encode(prefix: nostr.Nip19Prefix.nsec, data: '1' * 64),
  );
}

class _IdentityUpdateRelaySession extends RelaySessionNotifier {
  _IdentityUpdateRelaySession({this.profileRefresh});

  void setConnectionStatus(SessionStatus status) {
    state = SessionState(status: status);
  }

  Object? huddleHistoryError;

  /// Holds the next transcript access reads open until it completes.
  Future<void>? huddleHistoryGate;
  final Future<List<NostrEvent>>? profileRefresh;
  NostrFilter? identityFilter;
  NostrFilter? directIdentityFilter;
  List<NostrEvent> directIdentityProfiles = const [];
  void Function(NostrEvent)? _identityListener;
  void Function(String message)? _identityClosedListener;
  void Function(RelaySubscriptionStatus status)? _identityStatusListener;
  void Function(NostrEvent)? _membershipListener;
  void Function(RelaySubscriptionStatus status)? _membershipStatusListener;
  NostrEvent? membershipSnapshot;

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filter.tags['#h']?.contains(_huddleChannelId) == true) {
      await huddleHistoryGate;
      if (huddleHistoryError != null) throw huddleHistoryError!;
    }
    if (filter.kinds.length == 1 && filter.kinds.single == 0) {
      return profileRefresh ?? const [];
    }
    if (filter.kinds.contains(10100) && filter.kinds.length == 1) {
      directIdentityFilter = filter;
      return directIdentityProfiles;
    }
    return membershipSnapshot == null ? const [] : [membershipSnapshot!];
  }

  @override
  Future<void Function()> subscribeWithStatus(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
    required void Function(RelaySubscriptionStatus status) onStatusChanged,
    bool resumeSince = true,
  }) async {
    if (filter.kinds.contains(10100)) {
      identityFilter = filter;
      _identityListener = onEvent;
      _identityClosedListener = onClosed;
      _identityStatusListener = onStatusChanged;
      onStatusChanged(RelaySubscriptionStatus.ready);
      return () {
        if (identical(_identityListener, onEvent)) {
          _identityListener = null;
          _identityClosedListener = null;
          _identityStatusListener = null;
        }
      };
    }
    if (!filter.kinds.contains(39002)) {
      onStatusChanged(RelaySubscriptionStatus.ready);
      return () {};
    }
    _membershipListener = onEvent;
    _membershipStatusListener = onStatusChanged;
    onStatusChanged(RelaySubscriptionStatus.ready);
    return () {
      if (identical(_membershipListener, onEvent)) {
        _membershipListener = null;
        _membershipStatusListener = null;
      }
    };
  }

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async {
    if (filter.kinds.contains(10100)) {
      identityFilter = filter;
      _identityListener = onEvent;
      _identityClosedListener = onClosed;
    }
    return () {
      if (identical(_identityListener, onEvent)) {
        _identityListener = null;
        _identityClosedListener = null;
      }
    };
  }

  void emitProfile(NostrEvent event) {
    _identityListener?.call(event);
  }

  void emitAgentProfile({required String pubkey}) {
    _identityListener?.call(
      NostrEvent(
        id: 'agent-profile-$pubkey',
        pubkey: pubkey,
        createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
        kind: 10100,
        tags: const [],
        content: '{"name":"Agent"}',
        sig: 'sig',
      ),
    );
  }

  void closeIdentitySubscription() {
    _identityClosedListener?.call('unsupported filter');
  }

  void retryIdentitySubscription() {
    _identityStatusListener?.call(RelaySubscriptionStatus.retrying);
  }

  void readyIdentitySubscription() {
    _identityStatusListener?.call(RelaySubscriptionStatus.ready);
  }

  void beginMembershipReplay() {
    _membershipStatusListener?.call(RelaySubscriptionStatus.retrying);
  }

  void emitReplayedMembership(NostrEvent event) {
    membershipSnapshot = event;
    _membershipListener?.call(event);
    _membershipStatusListener?.call(RelaySubscriptionStatus.retrying);
  }

  void finishMembershipReplay() {
    _membershipStatusListener?.call(RelaySubscriptionStatus.ready);
  }

  void disconnect() {
    state = const SessionState(status: SessionStatus.disconnected);
  }

  void connect() {
    state = const SessionState(status: SessionStatus.connected);
  }
}

class _ProfileSubscriptionRelaySession extends RelaySessionNotifier {
  int profileSubscriptions = 0;

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async => const [];

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async => event;

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async {
    if (filter.kinds.contains(0)) profileSubscriptions++;
    return () {};
  }
}

class _HuddleReactionRelaySession extends RelaySessionNotifier {
  NostrFilter? reactionFilter;
  void Function(NostrEvent)? _reactionListener;
  var _nextEventId = 0;

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async => const [];

  @override
  Future<NostrEvent> publish(
    NostrEvent event, {
    Duration timeout = const Duration(seconds: 8),
    Future<bool> Function()? mayPublish,
  }) async => event;

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async {
    if (filter.kinds.contains(EventKind.huddleReaction)) {
      reactionFilter = filter;
      _reactionListener = onEvent;
      return () {
        if (identical(_reactionListener, onEvent)) {
          _reactionListener = null;
        }
      };
    }
    return () {};
  }

  void emitReaction({required String pubkey, required String emoji}) {
    _reactionListener?.call(
      NostrEvent(
        id: 'huddle-reaction-${_nextEventId++}',
        pubkey: pubkey,
        createdAt: DateTime.now().millisecondsSinceEpoch ~/ 1000,
        kind: EventKind.huddleReaction,
        tags: [
          ['h', _huddleChannelId],
          ['reaction', emoji],
          ['sender_name', 'Remote'],
        ],
        content: emoji,
        sig: 'sig',
      ),
    );
  }
}

class _FakeTypingNotifier extends ChannelTypingNotifier {
  final List<TypingEntry> _entries;
  _FakeTypingNotifier(this._entries, {String channelId = _channelId})
    : super(channelId);

  @override
  List<TypingEntry> build() => _entries;

  void setEntries(List<TypingEntry> entries) => state = entries;
}

class _SynchronousReadStateNotifier extends ReadStateNotifier {
  final ReadStateState _initialState;
  final Map<String, int> markedContexts = {};

  _SynchronousReadStateNotifier(this._initialState);

  @override
  ReadStateState build() => _initialState;

  @override
  void markContextRead(
    String contextId,
    int unixTimestamp, {
    bool clearForcedMessages = false,
    bool explicit = false,
  }) {
    markedContexts[contextId] = unixTimestamp;
    state = state.copyWithContext(contextId, unixTimestamp);
  }

  final List<String> clearedForcedContexts = [];

  /// Marks [contextId] unread on this device, as the message action does.
  void force(String contextId) =>
      _setForced({...state.forcedUnreadContexts, contextId: _channelId});

  @override
  bool markContextUnread(
    String contextId, {
    required String channelId,
    String? threadRootId,
    bool channelCatchUp = false,
  }) {
    force(contextId);
    return true;
  }

  void _setForced(Map<String, String> forced) => state = ReadStateState(
    isReady: state.isReady,
    pubkey: state.pubkey,
    contexts: state.contexts,
    version: state.version + 1,
    forcedUnreadContexts: forced,
  );

  @override
  void clearCovered({
    String? scope,
    Iterable<String> displayed = const [],
    Set<String> onScreen = const {},
  }) {
    final shown = displayed.map(msgContextKey).toSet();
    final kept = onScreen.map(msgContextKey).toSet();
    final cleared = [
      for (final MapEntry(:key, :value) in state.forcedUnreadContexts.entries)
        if (key.startsWith(msgContextPrefix) &&
            (shown.contains(key) || value == scope && !kept.contains(key)))
          key,
    ];
    if (cleared.isEmpty) return;
    clearedForcedContexts.addAll(cleared);
    _setForced(
      {...state.forcedUnreadContexts}
        ..removeWhere((key, _) => cleared.contains(key)),
    );
  }

  /// Forgets every mark so far, such as the catch-up on opening.
  void forgetMarks() {
    markedContexts.clear();
    state = _initialState;
  }

  /// Whether a synced channel clear fails, as when the primary is full.
  bool failClear = false;

  @override
  bool clearForcedUnread(String contextId) {
    clearedForcedContexts.add(contextId);
    if (failClear && contextId == _channelId) {
      state = ReadStateState(
        isReady: state.isReady,
        pubkey: state.pubkey,
        contexts: state.contexts,
        version: state.version + 1,
        forcedUnreadContexts: state.forcedUnreadContexts,
        failedClears: {contextId},
      );
      return false;
    }
    state = ReadStateState(
      isReady: state.isReady,
      pubkey: state.pubkey,
      contexts: state.contexts,
      version: state.version + 1,
      forcedUnreadContexts: {
        for (final entry in state.forcedUnreadContexts.entries)
          if (entry.key != contextId) entry.key: entry.value,
      },
    );
    return true;
  }
}

class _SeededInbox extends InboxLocalStateNotifier {
  _SeededInbox(this._baselines);
  final Map<String, int> _baselines;

  @override
  InboxLocalState build() =>
      InboxLocalState(doneIds: const {}, unreadBaselines: _baselines);
}

class _FakeProfileNotifier extends ProfileNotifier {
  @override
  // Fixed fixture identity must be available before DM presence is tracked.
  Future<UserProfile?> build() =>
      SynchronousFuture(const UserProfile(pubkey: 'self', displayName: 'Self'));
}

class _FakeChannelStarsNotifier extends ChannelStarsNotifier {
  @override
  ChannelStarsState build() => const ChannelStarsState(isReady: true);

  @override
  void starChannel(String channelId) => _setStarred(channelId, true);

  @override
  void unstarChannel(String channelId) => _setStarred(channelId, false);

  void _setStarred(String channelId, bool starred) {
    state = ChannelStarsState(
      isReady: true,
      store: ChannelStarStore(
        channels: {
          ...state.store.channels,
          channelId: ChannelStarEntry(starred: starred, updatedAt: 1),
        },
      ),
      version: state.version + 1,
    );
  }
}

class _FakeChannelMutesNotifier extends ChannelMutesNotifier {
  @override
  ChannelMutesState build() => const ChannelMutesState(isReady: true);

  @override
  void muteChannel(String channelId) => _setMuted(channelId, true);

  @override
  void unmuteChannel(String channelId) => _setMuted(channelId, false);

  void _setMuted(String channelId, bool muted) {
    state = ChannelMutesState(
      isReady: true,
      store: ChannelMuteStore(
        channels: {
          ...state.store.channels,
          channelId: ChannelMuteEntry(muted: muted, updatedAt: 1),
        },
      ),
      version: state.version + 1,
    );
  }
}

NostrEvent _profileEvent({
  required String id,
  required String pubkey,
  required int createdAt,
  required String name,
  List<List<String>> tags = const [],
}) => NostrEvent(
  id: id,
  pubkey: pubkey,
  createdAt: createdAt,
  kind: 0,
  tags: tags,
  content: jsonEncode({'name': name}),
  sig: 'sig',
);

List<String> _authTag(nostr.Keys owner, String agentPubkey) {
  final digest = SHA256Digest().process(
    Uint8List.fromList(
      utf8.encode('nostr:agent-auth:${agentPubkey.toLowerCase()}:'),
    ),
  );
  final message = digest
      .map((byte) => byte.toRadixString(16).padLeft(2, '0'))
      .join();
  return [
    'auth',
    owner.public,
    '',
    nostr.Schnorr.sign(secretKey: owner.secret, message: message),
  ];
}

class _FakeUserCacheNotifier extends UserCacheNotifier {
  final Map<String, UserProfile> _users;
  final Future<bool> Function(List<String>)? _preload;
  _FakeUserCacheNotifier(
    this._users, {
    Future<bool> Function(List<String>)? preload,
  }) : _preload = preload;

  @override
  Map<String, UserProfile> build() => _users;

  @override
  UserProfile? get(String pubkey) => _users[pubkey.toLowerCase()];

  @override
  Future<bool> preload(List<String> pubkeys) =>
      _preload?.call(pubkeys) ?? Future.value(true);

  @override
  Future<bool> refresh(List<String> pubkeys) => preload(pubkeys);

  @override
  void requestLinked(Iterable<String> pubkeys) => preload(pubkeys.toList());

  void replace(UserProfile profile) {
    state = {...state, profile.pubkey.toLowerCase(): profile};
  }
}

class _MutableHuddleMembersNotifier extends Notifier<List<ChannelMember>> {
  _MutableHuddleMembersNotifier(this._initialMembers);

  final List<ChannelMember> _initialMembers;

  @override
  List<ChannelMember> build() => _initialMembers;

  void replace(List<ChannelMember> members) => state = members;
}

/// Answers kind:39000 lookups for channels outside the loaded list.
class _SwitchableRelayConfigNotifier extends RelayConfigNotifier {
  @override
  RelayConfig build() => const RelayConfig(baseUrl: 'https://relay.example');

  // Each switch is a new config, as the app makes one per connection.
  void switchTo(String baseUrl) => state = RelayConfig(baseUrl: baseUrl);
}

class _ChannelMetadataRelaySession extends _IdentityUpdateRelaySession {
  _ChannelMetadataRelaySession({required this.metas, this.fail = false});

  final List<NostrEvent> metas;
  final bool fail;
  final metadataLookups = <String>[];

  /// Holds each lookup until completed, so a test can tap again mid-lookup.
  final gate = Completer<void>();

  static const unlistedId = '8c1d2e3f-0000-4000-8000-00000000000a';

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (!(filter.kinds.length == 1 && filter.kinds.single == 39000)) {
      return super.fetchHistory(filter, timeout: timeout);
    }
    final ids = filter.tags['#d'] ?? const <String>[];
    // The open page's own metadata reads pass through.
    if (!ids.contains(unlistedId)) {
      return super.fetchHistory(filter, timeout: timeout);
    }
    metadataLookups.addAll(ids);
    await gate.future;
    if (fail) throw StateError('relay unavailable');
    return [
      for (final event in metas)
        if (ids.contains(event.getTagValue('d'))) event,
    ];
  }
}

NostrEvent _channelMetadataEvent(
  String id,
  String name, {
  bool private = false,
}) => NostrEvent(
  id: 'meta-$id',
  pubkey: 'relay',
  createdAt: 2,
  kind: 39000,
  tags: [
    ['d', id],
    ['name', name],
    ['t', 'stream'],
    [private ? 'private' : 'public'],
  ],
  content: '',
  sig: 'sig',
);

class _FakeChannelsNotifier extends ChannelsNotifier {
  List<Channel> _channels;
  List<ChannelMember> backingMembers = [];
  List<ChannelMember> listedMembers = const [];

  @override
  List<ChannelMember> cachedMembersForChannel(String channelId) =>
      channelId == _huddleChannelId ? backingMembers : listedMembers;

  final Map<String, Map<String, ObservedUnreadEvent>> _observedUnread;

  _FakeChannelsNotifier(
    this._channels, {
    Map<String, List<ObservedUnreadEvent>> observedUnread = const {},
  }) : _observedUnread = {
         for (final entry in observedUnread.entries)
           entry.key: {for (final event in entry.value) event.id: event},
       };

  @override
  Map<String, Map<String, ObservedUnreadEvent>>
  get observedUnreadEventsByChannel => _observedUnread;

  @override
  Future<List<Channel>> build() => SynchronousFuture(_channels);

  void setChannels(List<Channel> channels) {
    _channels = channels;
    state = AsyncData(channels);
  }
}

class _FakeChannelActions extends ChannelActions {
  final Future<void> Function(String channelId)? onJoinChannel;
  final Future<void> Function(String channelId)? onRecheckJoin;
  final Future<void> Function(String channelId)? onLeaveChannel;
  final Future<void> Function(String channelId)? onArchiveChannel;
  final Future<void> Function(String channelId, List<String> pubkeys)?
  onAddMembers;
  final Future<void> Function(
    String channelId,
    String? name,
    String? description,
  )?
  onUpdateChannel;

  _FakeChannelActions(
    Ref ref, {
    this.onJoinChannel,
    this.onRecheckJoin,
    this.onLeaveChannel,
    this.onArchiveChannel,
    this.onAddMembers,
    this.onUpdateChannel,
  }) : super(
         ref: ref,
         session: ref.read(relaySessionProvider.notifier),
         signedEventRelay: SignedEventRelay(
           session: ref.read(relaySessionProvider.notifier),
           nsec: ref.read(relayConfigProvider).nsec,
         ),
         currentPubkey: 'self',
       );

  @override
  Future<void> joinChannel(String channelId) async {
    await onJoinChannel?.call(channelId);
  }

  @override
  Future<void> recheckJoin(String channelId) async {
    await onRecheckJoin?.call(channelId);
  }

  @override
  Future<void> addMembers({
    required String channelId,
    required List<String> pubkeys,
    String role = 'member',
  }) async {
    await onAddMembers?.call(channelId, pubkeys);
  }

  @override
  Future<void> leaveChannel(
    String channelId, {
    Future<bool> Function()? mayPublish,
  }) async {
    if (mayPublish != null && !await mayPublish()) return;
    await onLeaveChannel?.call(channelId);
  }

  @override
  Future<void> archiveChannel(String channelId) async {
    await onArchiveChannel?.call(channelId);
  }

  @override
  Future<void> updateChannel({
    required String channelId,
    String? name,
    String? description,
  }) async {
    await onUpdateChannel?.call(channelId, name, description);
  }
}

class _RecordingNavigatorObserver extends NavigatorObserver {
  final List<Route<dynamic>> pushedRoutes = [];
  final List<Route<dynamic>> poppedRoutes = [];

  @override
  void didPush(Route<dynamic> route, Route<dynamic>? previousRoute) {
    super.didPush(route, previousRoute);
    pushedRoutes.add(route);
  }

  @override
  void didPop(Route<dynamic> route, Route<dynamic>? previousRoute) {
    super.didPop(route, previousRoute);
    poppedRoutes.add(route);
  }
}

class _HuddleRelayConfigNotifier extends RelayConfigNotifier {
  final String _nsec = nostr.Keys.generate().nsec;

  @override
  RelayConfig build() =>
      RelayConfig(baseUrl: 'https://relay.example', nsec: _nsec);
}

final class _HuddleTestMedia implements HuddleMedia {
  _HuddleTestMedia({
    this.stopGate,
    this.permission = HuddleMicrophonePermission.granted,
  });

  final Future<void>? stopGate;
  final HuddleMicrophonePermission permission;
  final stopStarted = Completer<void>();
  final _states = StreamController<HuddleMediaState>.broadcast(sync: true);
  final _localFrames = StreamController<HuddleLocalAudioFrame>.broadcast(
    sync: true,
  );
  HuddleMediaState _state = const HuddleMediaState(
    phase: HuddleMediaPhase.idle,
  );

  @override
  HuddleMediaState get state => _state;

  @override
  Stream<HuddleMediaState> get states => _states.stream;

  @override
  Stream<HuddleLocalAudioFrame> get localAudioFrames => _localFrames.stream;

  @override
  Future<HuddleMediaCapabilities> discoverCapabilities() async {
    const capabilities = HuddleMediaCapabilities(
      platform: 'test',
      supportsAudioSession: true,
      supportsMicrophonePermission: true,
      supportsCapture: true,
      supportsPlayback: true,
      supportsOpusEncoding: true,
      supportsOpusDecoding: true,
    );
    _state = const HuddleMediaState(
      phase: HuddleMediaPhase.idle,
      capabilities: capabilities,
    );
    return capabilities;
  }

  @override
  Future<HuddleMicrophonePermission> requestMicrophonePermission() async =>
      permission;

  var openSettingsCalls = 0;

  @override
  Future<bool> openSystemSettings() async {
    openSettingsCalls += 1;
    return true;
  }

  @override
  Future<void> prepare() async {
    _emit(
      HuddleMediaState(
        phase: HuddleMediaPhase.prepared,
        capabilities: _state.capabilities,
      ),
    );
  }

  @override
  Future<void> start() async {
    _emit(
      HuddleMediaState(
        phase: HuddleMediaPhase.active,
        capabilities: _state.capabilities,
      ),
    );
  }

  @override
  Future<void> setMuted(bool muted) async {
    _emit(
      HuddleMediaState(
        phase: HuddleMediaPhase.active,
        capabilities: _state.capabilities,
        isMuted: muted,
        isSpeakerEnabled: _state.isSpeakerEnabled,
      ),
    );
  }

  @override
  Future<void> setSpeakerEnabled(bool enabled) async {
    _emit(
      HuddleMediaState(
        phase: HuddleMediaPhase.active,
        capabilities: _state.capabilities,
        isMuted: _state.isMuted,
        isSpeakerEnabled: enabled,
      ),
    );
  }

  void emitFailure() {
    scheduleMicrotask(() {
      _emit(
        HuddleMediaState(
          phase: HuddleMediaPhase.failed,
          capabilities: _state.capabilities,
          error: const HuddleMediaError(
            code: HuddleMediaErrorCode.platformFailure,
            message: 'Native audio failed.',
          ),
        ),
      );
    });
  }

  @override
  Future<void> playRemoteFrame(HuddleRemoteAudioFrame frame) async {}

  @override
  Future<void> removeRemotePeer(int peerIndex) async {}

  @override
  Future<void> stop() async {
    if (!stopStarted.isCompleted) stopStarted.complete();
    if (stopGate case final gate?) await gate;
    scheduleMicrotask(() {
      _emit(
        HuddleMediaState(
          phase: HuddleMediaPhase.stopped,
          capabilities: _state.capabilities,
        ),
      );
    });
  }

  @override
  Future<void> dispose() => stop();

  void _emit(HuddleMediaState state) {
    _state = state;
    _states.add(state);
  }
}

final class _HuddleTestTransport implements HuddleTransportClient {
  _HuddleTestTransport({
    this.connectError,
    this.connectGate,
    Map<int, HuddlePeer> peers = const {
      1: HuddlePeer(pubkey: 'desktop', peerIndex: 1, epoch: 0),
      2: HuddlePeer(pubkey: 'self', peerIndex: 2, epoch: 0),
    },
  }) : _peers = Map<int, HuddlePeer>.from(peers);

  final HuddleTransportError? connectError;
  final Future<void>? connectGate;
  final Map<int, HuddlePeer> _peers;
  final _states = StreamController<HuddleTransportState>.broadcast(sync: true);
  final _remoteFrames = StreamController<HuddleRemoteAudioFrame>.broadcast(
    sync: true,
  );
  final _peerEvents = StreamController<HuddlePeerEvent>.broadcast(sync: true);
  final _issues = StreamController<HuddleTransportError>.broadcast(sync: true);
  HuddleTransportState _state = HuddleTransportState.idle();

  void emitPeerJoin(HuddlePeer peer) {
    _peers[peer.peerIndex] = peer;
    _state = HuddleTransportState(
      phase: HuddleTransportPhase.connected,
      localPeerIndex: _state.localPeerIndex,
      peers: _peers,
    );
    _states.add(_state);
    _peerEvents.add(
      HuddlePeerEvent(type: HuddlePeerEventType.joined, peer: peer),
    );
  }

  void emitPeerLeave(int peerIndex) {
    final peer = _peers.remove(peerIndex);
    if (peer == null) return;
    _state = HuddleTransportState(
      phase: HuddleTransportPhase.connected,
      localPeerIndex: _state.localPeerIndex,
      peers: _peers,
    );
    _states.add(_state);
    _peerEvents.add(
      HuddlePeerEvent(type: HuddlePeerEventType.left, peer: peer),
    );
  }

  void emitRemoteAudio({
    int peerIndex = 1,
    int levelDbov = -30,
    int sequence = 1,
  }) {
    _remoteFrames.add(
      HuddleRemoteAudioFrame(
        peerIndex: peerIndex,
        epoch: 0,
        header: HuddleAudioHeader(
          sequence: sequence,
          timestamp48k: 960,
          levelDbov: levelDbov,
          flags: 0,
        ),
        opusPayload: Uint8List.fromList([1, 2, 3]),
      ),
    );
  }

  @override
  HuddleTransportState get state => _state;

  @override
  Stream<HuddleTransportState> get states => _states.stream;

  @override
  Stream<HuddleRemoteAudioFrame> get remoteAudioFrames => _remoteFrames.stream;

  @override
  Stream<HuddlePeerEvent> get peerEvents => _peerEvents.stream;

  @override
  Stream<HuddleTransportError> get issues => _issues.stream;

  @override
  Future<void> connect() async {
    if (connectGate case final gate?) await gate;
    if (connectError case final error?) throw error;
    _state = HuddleTransportState(
      phase: HuddleTransportPhase.connected,
      localPeerIndex: 2,
      peers: _peers,
    );
    _states.add(_state);
  }

  @override
  void sendOpusFrame({
    required HuddleAudioHeader header,
    required Uint8List opusPayload,
  }) {}

  @override
  Future<void> disconnect() async {
    _state = HuddleTransportState(phase: HuddleTransportPhase.disconnected);
    _states.add(_state);
  }

  @override
  Future<void> dispose() => disconnect();
}

class _RecordingRelaySocket extends RelaySocket {
  _RecordingRelaySocket()
    : super(
        wsUrl: 'wss://relay.example',
        nsec: null,
        onMessage: (_) {},
        onConnected: () {},
        onDisconnected: (_) {},
      );

  final List<List<dynamic>> messages = [];

  @override
  void send(List<dynamic> payload) => messages.add(payload);

  @override
  void dispose() {}
}

NostrFilter _filterForChannel(String channelId) => NostrFilter(
  kinds: EventKind.channelEventKinds,
  tags: {
    '#h': [channelId],
  },
  limit: 0,
);

List<String> _replayedChannelIds(_RecordingRelaySocket socket) => socket
    .messages
    .where((message) => message.first == 'REQ')
    .map(
      (message) =>
          ((message[2] as Map<String, dynamic>)['#h'] as List).single as String,
    )
    .toList();

final _transparentPng = base64Decode(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
);

class _TestNavigatorObserver extends NavigatorObserver {
  int pushCount = 0;

  @override
  void didPush(Route<dynamic> route, Route<dynamic>? previousRoute) {
    pushCount += 1;
    super.didPush(route, previousRoute);
  }
}

/// Avatar fallback initial in the channel-details member preview row keyed
/// to [pubkey] — asserts at the production seam (the rendered
/// `_ChannelMemberPreviewRow`), not the label helper.
String _previewRowAvatarInitial(WidgetTester tester, String pubkey) {
  final row = find.byKey(ValueKey('channel-details-member-$pubkey'));
  final avatar = find.descendant(of: row, matching: find.byType(AvatarImage));
  final initial = tester.widget<Text>(
    find.descendant(of: avatar, matching: find.byType(Text)),
  );
  return initial.data!;
}

class _MutableColorProfileNotifier extends ProfileNotifier {
  @override
  Future<UserProfile?> build() => SynchronousFuture(null);

  void setProfileState(AsyncValue<UserProfile?> value) => state = value;
}

class _RecordingOrdinarySender implements SendMessage {
  final sent = <String>[];
  final channels = <Channel?>[];
  final parents = <String?>[];
  final recipients = <List<String>?>[];
  @override
  Future<void> call({
    required String channelId,
    required String content,
    String? parentEventId,
    String? rootEventId,
    List<String>? mentionPubkeys,
    Channel? channel,
    List<List<String>> mediaTags = const [],
    FutureOr<void> Function(NostrEvent)? beforePublish,
    void Function()? validateDelivery,
    Future<bool> Function()? mayPublish,
  }) async {
    sent.add(content);
    channels.add(channel);
    parents.add(parentEventId);
    recipients.add(mentionPubkeys);
  }
}

class _SoloMetadataRelaySession extends RelaySessionNotifier {
  final fixture =
      jsonDecode(File('../test-fixtures/solo-creation.json').readAsStringSync())
          as Map<String, dynamic>;
  String get creator => fixture['creator'] as String;
  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async => [
    for (final filter in filters)
      ...await fetchHistory(filter, timeout: timeout),
  ];
  bool solo = false;
  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);
  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filter.kinds.contains(39002)) {
      return [
        NostrEvent(
          id: 'membership',
          pubkey: 'relay',
          createdAt: 1,
          kind: 39002,
          tags: [
            ['d', _channelId],
            ['p', creator],
          ],
          content: '',
          sig: '',
        ),
      ];
    }
    if (filter.kinds.contains(39000)) {
      return [
        NostrEvent(
          id: solo ? 'new' : 'old',
          pubkey: 'relay',
          createdAt: solo ? 2 : 1,
          kind: 39000,
          tags: [
            ['d', _channelId],
            ['name', 'Solo'],
            ['private'],
            if (solo) ...[
              for (final tag in fixture['identity_tags'] as List)
                List<String>.from(tag as List),
            ] else ...[
              ['t', 'stream'],
              ['P', creator],
            ],
          ],
          content: '',
          sig: '',
        ),
      ];
    }
    return [];
  }

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function()? onEose,
    void Function(String)? onClosed,
  }) async => () {};
}

void _noAgentChoice() {}
