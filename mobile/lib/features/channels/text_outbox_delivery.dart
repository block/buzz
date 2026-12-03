import 'package:flutter/foundation.dart';

import '../../shared/mentions/mention_tags.dart';
import '../../shared/outbox/text_outbox_store.dart';
import '../../shared/relay/relay.dart';
import 'queued_event_journal.dart';
import 'send_message_provider.dart';

/// Delivers a scope's queued messages in order through the normal sender.
///
/// Each send runs inside a [QueuedEventJournal], so the sender saves a new
/// signature before it can reach the socket and republishes a saved one
/// unchanged. Only the sender decides a saved event was never stored: after
/// the relay refuses it as expired and a strong read misses it.
final class TextOutboxDelivery {
  TextOutboxDelivery({
    required this.store,
    required this.releaseDraft,
    required this.sender,
    this.prepare,
    required this.showAccepted,
  });

  final TextOutboxStore store;
  final Future<bool> Function(TextOutboxMessage) releaseDraft;
  final SendMessage sender;

  /// Checks a row that has never been signed before its first signature.
  final Future<void> Function(TextOutboxMessage)? prepare;

  /// Reports the accepted event, or null when it was never signed here.
  final void Function(TextOutboxMessage, NostrEvent?) showAccepted;

  /// Delivers pending messages in commit order. Returns true when a temporary
  /// failure needs a scheduled retry.
  Future<bool> drain(TextOutboxScope scope, bool Function() isCurrent) async {
    // Startup first removes sends for memberships no longer saved.
    await store.reconciled;
    for (final message in await store.list(scope)) {
      if (!isCurrent()) return false;
      if (message.status != TextOutboxStatus.pending) continue;
      final retry = await _send(scope, message, isCurrent);
      if (retry) return true;
    }
    return false;
  }

  Future<bool> _send(
    TextOutboxScope scope,
    TextOutboxMessage message,
    bool Function() isCurrent,
  ) async {
    void validateScope() {
      if (!isCurrent() || store.isRetiring(scope.communityId)) {
        throw ActiveCommunityChangedError('Queued send changed communities.');
      }
    }

    var signed = message.signedEvent;
    final journal = QueuedEventJournal(signed, (event) async {
      validateScope();
      if (event.pubkey != scope.pubkey) {
        throw ActiveCommunityChangedError('Queued send changed signers.');
      }
      await store.saveSignature(scope, message.id, event);
      signed = event;
    });
    try {
      if (!await releaseDraft(message)) return true;
      validateScope();
      await journal.run(() async {
        if (message.signedEvent == null) await prepare?.call(message);
        validateScope();
        final draft = message.draft;
        final saved = message.signedEvent;
        // The recipients were settled when the text was queued. Passing no
        // channel keeps a later member read from changing them, so a saved
        // signature still matches the message it was made for.
        await sender.call(
          channelId: draft.channelId,
          content: draft.content,
          mentionPubkeys: draft.recipients,
          parentEventId: draft.parentId,
          rootEventId: draft.rootId,
          mediaTags: [
            ...draft.tags,
            // The row id keeps two sends of the same text signed in the same
            // second apart; a saved event keeps the identity it was signed
            // with.
            if (saved == null)
              ['client-id', message.id]
            else
              for (final tag in saved.tags)
                if (tag.isNotEmpty && (tag[0] == 'client-id' || tag[0] == 'ms'))
                  tag,
          ],
          validateDelivery: validateScope,
          // Sign-out can begin while the publish waits on the relay's rate
          // limit, so the fence is checked again right before the socket.
          mayPublish: () async =>
              isCurrent() && !store.isRetiring(scope.communityId),
        );
      });
      validateScope();
      if (journal.deleted) {
        await store.remove(scope, message.id);
        return false;
      }
      showAccepted(message, signed);
      await store.remove(scope, message.id);
      return false;
    } on ActiveCommunityChangedError {
      return false;
    } on QueuedDeliveryUnconfirmed {
      // Expired and not on the relay: those bytes can never be delivered.
      if (!isCurrent()) return false;
      await store.markNotSent(scope, message.id);
      return false;
    } on RelayEventRejectedException catch (error) {
      if (!isCurrent()) return false;
      final transient = switch (error.reason) {
        RelayReason.rateLimited || RelayReason.error => true,
        _ => false,
      };
      if (!transient) {
        await store.setStatus(scope, message.id, TextOutboxStatus.failed);
      }
      return transient;
    } on Exception catch (error) {
      // The sender looked up a saved event before reporting either error,
      // and the relay does not have it. Wait for Retry rather than blocking
      // every send behind this one.
      if (error is MentionTagException || error is QueuedEventChanged) {
        if (!isCurrent()) return false;
        await store.markNotSent(scope, message.id);
        return false;
      }
      debugPrint('Queued send will retry: ${error.runtimeType}');
      return isCurrent();
    } catch (error) {
      debugPrint('Queued send will retry: ${error.runtimeType}');
      return isCurrent();
    }
  }
}
