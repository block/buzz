part of 'hosted_flow.dart';

const _verifyPath = '/v1/buzz/nostr-identities/verify';

/// Definitive rejection of binding an account's chosen key, valid only for
/// the attempt that observed it.
typedef _RejectedBinding = ({String subject, String pubkey, int generation});

/// Verify refused to bind the chosen key to this account (409
/// `pubkey_already_bound`), such as a key unpaired on the web, which retires it
/// for good.
enum _BindingFailure { refused }

/// The only verify conflict that is evidence against the submitted key. Others
/// (another key bound first, a consumed challenge) say nothing about it.
const _refusedKeyReason = 'pubkey_already_bound';

/// Recovery when binding the chosen key was definitively rejected.
extension HostedFlowIdentityRecovery on HostedFlow {
  bool get canChooseDifferentIdentity {
    final rejected = _rejectedBinding;
    // A paired transfer pins its key, so there is no other identity to choose.
    return _pairedPubkey == null &&
        stage == HostedFlowStage.blocked &&
        (problem == HostedFlowProblem.requestRejected ||
            problem == HostedFlowProblem.identityRefused) &&
        rejected != null &&
        rejected.generation == _generation &&
        rejected.subject == account.account?.subject;
  }

  /// Release this account's copy of the rejected key (kept elsewhere) and
  /// return to identity choice.
  Future<void> chooseDifferentIdentity() {
    final rejected = _rejectedBinding;
    if (!canChooseDifferentIdentity || rejected == null) return Future.value();
    final shown = problem;
    final generation = _nextGeneration();
    _set(HostedFlowStage.working);
    return _enqueue(() async {
      var released = false;
      try {
        released = await identity.releaseRejected(
          rejected.pubkey,
          subject: rejected.subject,
          isCurrent: _isCurrent(generation),
        );
      } catch (_) {
        if (_disposed ||
            generation != _generation ||
            account.account?.subject != rejected.subject) {
          rethrow;
        }
      }
      if (_disposed || generation != _generation) return;
      if (released) return _continue(generation);
      // The rejection still stands, so the choice can be made again.
      _rejectedBinding = (
        subject: rejected.subject,
        pubkey: rejected.pubkey,
        generation: generation,
      );
      _set(HostedFlowStage.blocked, shown);
    });
  }

  /// Run [bind], recording only a definitive 4xx on verify for this attempt,
  /// account and key as evidence against it.
  Future<void> _observeBinding(
    String subject,
    String pubkey,
    int generation,
    Future<void> Function() bind,
  ) async {
    account.lastRejectedRequest = null;
    try {
      await bind();
    } on AccountFailure catch (failure, stackTrace) {
      if (failure == AccountFailure.rejected &&
          account.lastRejectedRequest?.path == _verifyPath &&
          account.account?.subject == subject) {
        _rejectedBinding = (
          subject: subject,
          pubkey: pubkey,
          generation: generation,
        );
        // A paired transfer pins its key and has no other identity to offer,
        // so it keeps the generic rejection.
        if (_pairedPubkey == null &&
            account.lastRejectedRequest?.status == 409 &&
            account.lastRejectedRequest?.reason == _refusedKeyReason) {
          // Persisted before any release, so a restart after a replacement
          // key is saved still sets the refused key aside. An unrecorded
          // refusal keeps the generic rejection; signing in again verifies
          // and records it.
          try {
            await identity.recordRefused(pubkey, subject: subject);
          } on AccountIdentityFailure {
            Error.throwWithStackTrace(failure, stackTrace);
          }
          throw _BindingFailure.refused;
        }
      }
      rethrow;
    }
  }
}
