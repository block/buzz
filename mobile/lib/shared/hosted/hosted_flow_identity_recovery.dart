part of 'hosted_flow.dart';

const _verifyPath = '/v1/buzz/nostr-identities/verify';

/// Definitive rejection of binding an account's chosen key, valid only for
/// the attempt that observed it.
typedef _RejectedBinding = ({String subject, String pubkey, int generation});

/// Keys the account service refused to bind to an account (409 on verify),
/// such as a key unpaired on the web, which retires it for good.
typedef _RefusedKeys = ({String subject, Set<String> pubkeys});

/// Verify refused to bind the chosen key to this account.
enum _BindingFailure { refused }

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
          refused: _refusedFor(rejected.subject),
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

  /// Keys refused for [subject] during this flow; other accounts' are not.
  Set<String> _refusedFor(String subject) {
    final refused = _refusedKeys;
    return refused != null && refused.subject == subject
        ? refused.pubkeys
        : const {};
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
    } on AccountFailure catch (failure) {
      if (failure == AccountFailure.rejected &&
          account.lastRejectedRequest?.path == _verifyPath &&
          account.account?.subject == subject) {
        _rejectedBinding = (
          subject: subject,
          pubkey: pubkey,
          generation: generation,
        );
        if (account.lastRejectedRequest?.status == 409) {
          _refusedKeys = (
            subject: subject,
            pubkeys: {..._refusedFor(subject), pubkey},
          );
          throw _BindingFailure.refused;
        }
      }
      rethrow;
    }
  }
}
