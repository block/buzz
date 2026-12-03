import 'dart:async';
import 'package:flutter/foundation.dart' show listEquals;
import 'queued_event_journal.dart';

import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/mentions/mention_tags.dart';
import '../../shared/relay/relay.dart';
import '../channels/channel_management_provider.dart';
import '../../shared/profile/user_cache_provider.dart';
import '../../shared/profile/user_profile.dart';
import 'channel.dart';
import 'composer_send_origin.dart';
import 'me/me_messages_provider.dart';
import 'channel_messages_provider.dart';
import 'message_mention_pubkeys.dart';
import 'local_message_send_animation_provider.dart';

/// Sends messages by signing an event with the user's nsec and publishing it
/// over the relay's NIP-42-authenticated WebSocket session.
class SendMessage {
  final SignedEventRelay _signedEventRelay;
  final Future<List<ChannelMember>> Function(String channelId) _fetchMembers;
  final Map<String, UserProfile> Function() _readUserCache;
  final void Function(String channelId, NostrEvent event) _addLocalMessage;
  final void Function(String channelId, String eventId)
  _markLocalMessageForAnimation;
  final void Function(String channelId, String eventId) _completeLocalMessage;
  final void Function(String channelId, String eventId) _removeLocalMessage;
  final bool Function()? _isDeliveryValid;

  SendMessage({
    required SignedEventRelay signedEventRelay,
    required Future<List<ChannelMember>> Function(String channelId)
    fetchMembers,
    required Map<String, UserProfile> Function() readUserCache,
    required void Function(String channelId, NostrEvent event) addLocalMessage,
    void Function(String channelId, String eventId)?
    markLocalMessageForAnimation,
    required void Function(String channelId, String eventId)
    completeLocalMessage,
    required void Function(String channelId, String eventId) removeLocalMessage,
    bool Function()? isDeliveryValid,
  }) : _signedEventRelay = signedEventRelay,
       _fetchMembers = fetchMembers,
       _readUserCache = readUserCache,
       _addLocalMessage = addLocalMessage,
       _markLocalMessageForAnimation =
           markLocalMessageForAnimation ?? ((_, _) {}),
       _completeLocalMessage = completeLocalMessage,
       _removeLocalMessage = removeLocalMessage,
       _isDeliveryValid = isDeliveryValid;

  /// Send a text message to a channel.
  ///
  /// For thread replies, pass [parentEventId] and optionally [rootEventId].
  /// If [rootEventId] is null it defaults to [parentEventId] (direct reply to
  /// thread head). Tags are built to match the desktop's `buildReplyTags`
  /// convention with `root` / `reply` markers. Pass [mediaTags] to append
  /// relay-validated `imeta` tags and NIP-30 `emoji` tags. [mayPublish] is
  /// asked after every wait, once the event is signed and shown locally and
  /// right before it is published; when it says no, nothing is published,
  /// the local message is removed and this throws.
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
    _ensureDeliveryValid();
    // Use explicitly passed pubkeys, or resolve @mentions against
    // channel members to avoid matching the wrong user.
    final explicitMentions =
        mentionPubkeys ?? await _resolveMentions(content, channelId);
    final authorPubkey = _signedEventRelay.pubkey;
    final dmRecipientPubkeys = channel?.isDm == true
        ? await _fetchDmRecipientPubkeys(channelId, channel!, authorPubkey)
        : null;
    final resolvedMentions = dmRecipientPubkeys != null
        ? messageMentionPubkeys(
            channel: channel!,
            senderPubkey: authorPubkey,
            explicitMentions: explicitMentions,
            dmRecipientPubkeys: dmRecipientPubkeys,
          )
        : explicitMentions;

    final journal = QueuedEventJournal.current;
    final saved = journal?.event;
    final List<List<String>> tags;
    try {
      tags = await _outgoingTags(
        channelId: channelId,
        parentEventId: parentEventId,
        rootEventId: rootEventId,
        recipients: resolvedMentions,
        additionalTags: mediaTags,
        authorPubkey: authorPubkey,
        dmRecipientPubkeys: dmRecipientPubkeys,
      );
      if (saved != null &&
          (saved.pubkey != authorPubkey ||
              saved.kind != EventKind.streamMessage ||
              saved.content != content ||
              saved.tags.length != tags.length ||
              !Iterable<int>.generate(
                tags.length,
              ).every((i) => listEquals(saved.tags[i], tags[i])))) {
        throw QueuedEventChanged();
      }
    } on Exception catch (error) {
      // A saved event may already be on the relay even though the message
      // would no longer be sent the same way, so check before reporting it.
      if (saved == null ||
          (error is! MentionTagException && error is! QueuedEventChanged)) {
        rethrow;
      }
      _ensureDeliveryValid();
      if (await _signedEventRelay.containsEvent(saved)) return;
      throw QueuedDeliveryUnconfirmed();
    }

    _ensureDeliveryValid();
    NostrEvent? localMessage;
    try {
      Future<void> insert(NostrEvent event) async {
        await beforePublish?.call(event);
        _ensureDeliveryValid();
        validateDelivery?.call();
        localMessage = event;
        _markLocalMessageForAnimation(channelId, event.id);
        _addLocalMessage(channelId, event);
        ComposerSendOrigin.didInsertLocalMessage();
      }

      Future<void> signAndSend() async {
        await _signedEventRelay.submit(
          kind: EventKind.streamMessage,
          content: content,
          tags: tags,
          onSigned: (event) async {
            await journal?.persist(event);
            await insert(event);
          },
          mayPublish: mayPublish,
        );
      }

      if (saved == null) {
        await signAndSend();
      } else {
        await insert(saved);
        try {
          await _signedEventRelay.publishExisting(
            saved,
            mayPublish: mayPublish,
          );
        } catch (failure) {
          if (!failure.toString().contains(
            'invalid: event timestamp too far from server time',
          )) {
            rethrow;
          }
          _ensureDeliveryValid();
          if (!await _signedEventRelay.containsEvent(saved)) {
            throw QueuedDeliveryUnconfirmed();
          }
        }
      }
      final event = localMessage;
      if (event != null) _completeLocalMessage(channelId, event.id);
    } catch (error) {
      final event = localMessage;
      try {
        final acknowledgementLost =
            error is RelayAckLostError || error is RelayAckTimeoutError;
        // A journaled send already has a durable owner that retries it.
        if (journal != null ||
            (error is! RelayNotConnectedError &&
                !(acknowledgementLost && event != null))) {
          rethrow;
        }
        final fallback = ComposerSendOrigin.queueAfterConnectionLoss(
          acknowledgementLost ? event : null,
        );
        if (fallback == null) rethrow;
        await fallback;
        ComposerSendOrigin.finishQueuedSend();
      } finally {
        // A saved send shows as its Pending row until the relay accepts it.
        if (event != null) _removeLocalMessage(channelId, event.id);
      }
    }
  }

  Future<List<List<String>>> _outgoingTags({
    required String channelId,
    required String? parentEventId,
    required String? rootEventId,
    required List<String> recipients,
    required List<List<String>> additionalTags,
    required String? authorPubkey,
    Set<String>? dmRecipientPubkeys,
  }) async {
    // Normalize mentions: lowercase, deduplicate, exclude self (matching
    // the desktop's normalizeMentionPubkeys).
    final selfLower = authorPubkey?.toLowerCase();
    final seenMentions = <String>{?selfLower};
    final normalizedMentions = <String>[
      for (final pk in recipients)
        if (seenMentions.add(pk.toLowerCase())) pk,
    ];

    // Two-field `mention` tags are references; they go through the same
    // writer as recipients so a bad key rejects the message.
    bool isReference(List<String> tag) =>
        tag.length == 2 && tag[0] == 'mention';
    final references = [
      for (final tag in additionalTags)
        if (isReference(tag)) tag[1],
    ];
    final mentionTags = writeMentionTags(
      recipients: normalizedMentions,
      references: references,
      members: normalizedMentions.isEmpty
          ? const {}
          : await _recipientMembers(channelId, dmRecipientPubkeys, selfLower),
    );

    return <List<String>>[
      ['h', channelId],
      if (parentEventId != null) ..._buildReplyTags(parentEventId, rootEventId),
      ...mentionTags,
      for (final tag in additionalTags)
        if (!isReference(tag)) tag,
    ];
  }

  /// Resolve every identity that is actually a current member of this DM.
  ///
  /// Membership is authoritative for delivery. The channel metadata's `p`
  /// tags can lag membership changes, so they are only used when the membership
  /// snapshot is unavailable.
  Future<Set<String>> _fetchDmRecipientPubkeys(
    String channelId,
    Channel channel,
    String? authorPubkey,
  ) async {
    List<ChannelMember>? members;
    try {
      members = await _fetchMembers(channelId);
    } catch (_) {
      // Fall back to metadata below so an unavailable membership query does
      // not block ordinary DM sends.
    }

    final author = authorPubkey?.toLowerCase();
    return {
      for (final participant in dmParticipantPubkeys(channel, members))
        if (participant.trim().isNotEmpty &&
            participant.toLowerCase() != author)
          participant.toLowerCase(),
      ...?Zone.current[_confirmedDmMembers] as Set<String>?,
    };
  }

  /// Keys that can be recipients: DM participants, or the channel's current
  /// members. The sender always counts as a member.
  Future<Set<String>> _recipientMembers(
    String channelId,
    Set<String>? dmRecipientPubkeys,
    String? self,
  ) async {
    final members =
        dmRecipientPubkeys ??
        {
          for (final member in await _fetchMembers(channelId))
            member.pubkey.toLowerCase(),
        };
    return {...members, ?self};
  }

  void _ensureDeliveryValid() {
    if (_isDeliveryValid?.call() == false) {
      throw ActiveCommunityChangedError(
        'Message delivery cancelled because the active community changed',
      );
    }
  }

  /// Resolve @mentions to pubkeys, scoped to channel members.
  ///
  /// Fetches channel members from the relay and matches @names only
  /// against members of that channel. Falls back to the full user cache
  /// if the member fetch fails.
  Future<List<String>> _resolveMentions(
    String content,
    String channelId,
  ) async {
    final mentionPattern = RegExp(r'@(\w+)');
    final matches = mentionPattern.allMatches(content);
    if (matches.isEmpty) return const [];

    // Try to get channel member pubkeys for scoped resolution.
    Set<String>? memberPubkeys;
    try {
      final members = await _fetchMembers(channelId);
      memberPubkeys = {for (final m in members) m.pubkey.toLowerCase()};
    } catch (_) {
      // Non-fatal — fall through to unscoped cache lookup.
    }

    final cache = _readUserCache();
    final pubkeys = <String>{};

    for (final match in matches) {
      final name = match.group(1)?.toLowerCase();
      if (name == null || name.isEmpty) continue;

      for (final profile in cache.values) {
        final displayName = profile.displayName?.toLowerCase();
        if (displayName == null) continue;

        // Match against full display name or first word.
        final firstName = displayName.split(RegExp(r'\s+')).first;
        if (displayName != name && firstName != name) continue;

        // If we have channel members, only match members of this channel.
        if (memberPubkeys != null &&
            !memberPubkeys.contains(profile.pubkey.toLowerCase())) {
          continue;
        }

        pubkeys.add(profile.pubkey);
        break;
      }
    }

    return pubkeys.toList();
  }

  /// Build `e`-tags for a thread reply, matching the desktop convention:
  /// - Direct reply to thread head: `["e", id, "", "reply"]`
  /// - Nested reply: `["e", rootId, "", "root"]` + `["e", parentId, "", "reply"]`
  static List<List<String>> _buildReplyTags(
    String parentEventId,
    String? rootEventId,
  ) {
    final root = rootEventId ?? parentEventId;
    if (parentEventId == root) {
      return [
        ['e', root, '', 'reply'],
      ];
    }
    return [
      ['e', root, '', 'root'],
      ['e', parentEventId, '', 'reply'],
    ];
  }
}

final sendMessageProvider = Provider<SendMessage>((ref) => _sender(ref));

/// Shares signing and delivery with channels, with Me's flat optimistic reader.
final meSendMessageProvider = Provider<SendMessage>(
  (ref) => _sender(ref, personal: true),
);

final _confirmedDmMembers = Object();

/// Runs [send], counting [pubkeys] as members of every DM it sends to: agents
/// the relay just confirmed joined, which a membership read may not show yet.
Future<T> withConfirmedDmMembers<T>(
  Iterable<String> pubkeys,
  Future<T> Function() send,
) => pubkeys.isEmpty
    ? send()
    : runZoned(
        send,
        zoneValues: {
          _confirmedDmMembers: {for (final key in pubkeys) key.toLowerCase()},
        },
      );

/// Delivers saved sends without touching a timeline. A saved send shows as
/// its outbox row until the relay accepts it, so delivery never opens a
/// conversation and a retry never flashes a bubble.
final outboxSendMessageProvider = Provider<SendMessage>(
  (ref) => _sender(ref, timeline: false),
);

/// Shows an accepted saved send in its conversation, if a page shows it.
/// A chat the user left stays cached, and reading it would rebuild it and
/// subscribe again, so the live subscription shows it there instead.
final showOutboxAcceptedProvider = Provider(
  (ref) =>
      ({
        required String channelId,
        required bool personal,
        required NostrEvent event,
      }) {
        final messages = (personal
            ? meMessagesProvider
            : channelMessagesProvider)(channelId);
        if (!ref.read(relaySessionProvider.notifier).showsChannel(channelId) ||
            !ref.exists(messages)) {
          return;
        }
        ref.read(messages.notifier)
          ..addLocalMessage(event)
          ..completeLocalMessage(event.id);
      },
);

SendMessage _sender(Ref ref, {bool personal = false, bool timeline = true}) {
  final messages = personal ? meMessagesProvider : channelMessagesProvider;
  final config = ref.watch(relayConfigProvider);
  return SendMessage(
    signedEventRelay: SignedEventRelay(
      session: ref.read(relaySessionProvider.notifier),
      nsec: config.nsec,
    ),
    fetchMembers: (channelId) =>
        ref.read(channelMembersProvider(channelId).future),
    readUserCache: () => ref.read(userCacheProvider),
    addLocalMessage: (channelId, event) {
      if (timeline) {
        ref.read(messages(channelId).notifier).addLocalMessage(event);
      }
    },
    markLocalMessageForAnimation: (channelId, eventId) {
      if (timeline) {
        ref
            .read(localMessageSendAnimationProvider(channelId).notifier)
            .mark(eventId);
      }
    },
    completeLocalMessage: (channelId, eventId) {
      if (timeline) {
        ref.read(messages(channelId).notifier).completeLocalMessage(eventId);
      }
    },
    removeLocalMessage: (channelId, eventId) {
      if (timeline) {
        ref.read(messages(channelId).notifier).removeLocalMessage(eventId);
      }
    },
    isDeliveryValid: () {
      final currentConfig = ref.read(relayConfigProvider);
      return currentConfig.baseUrl == config.baseUrl &&
          currentConfig.nsec == config.nsec;
    },
  );
}
