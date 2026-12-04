part of '../compose_bar.dart';

/// Starts reading the relay's information once [candidate], an agent
/// outside the DM [channel], is picked, so the send usually finds it loaded:
/// see [relayInformationProvider] and [_dmAddsAgentsInPlace].
void _loadDmRelayInformation(
  WidgetRef ref,
  Channel? channel,
  MentionCandidate candidate,
  AsyncValue<List<ChannelMember>> members,
) {
  if (channel?.isDm != true || !candidate.isAgent) return;
  final pubkey = candidate.pubkey.toLowerCase();
  final known = members.asData?.value ?? const <ChannelMember>[];
  if (known.any((member) => member.pubkey.toLowerCase() == pubkey)) return;
  final relayUrl = ref.read(relayConfigProvider).baseUrl;
  ref.read(relayInformationProvider(relayUrl).future).ignore();
}

/// How long a send that would ask about an outside agent waits for relay
/// information it hasn't loaded yet, as after a restored draft or a reconnect.
const _dmRelayInformationWait = Duration(seconds: 5);

/// A DM send couldn't learn whether its relay adds agents in place, so it
/// sends nothing rather than say they can't be added.
class _DmAgentCheckFailed implements Exception {
  const _DmAgentCheckFailed();
}

/// Whether this community's relay adds agents to a DM of [memberPubkeys] in
/// place. Waits for relay information still loading, up to
/// [_dmRelayInformationWait]; throws [_DmAgentCheckFailed] when the read fails
/// or doesn't answer in time. A failed read is dropped so a retry reads again.
/// The relay's moderation DM only carries its notices, so nobody joins it.
Future<bool> _dmAddsAgentsInPlace(
  WidgetRef ref,
  Set<String> memberPubkeys,
) async {
  final information = relayInformationProvider(
    ref.read(relayConfigProvider).baseUrl,
  );
  final RelayInformation info;
  try {
    info = await ref
        .read(information.future)
        .timeout(
          _dmRelayInformationWait,
          onTimeout: () => throw const _DmAgentCheckFailed(),
        );
  } on _DmAgentCheckFailed {
    rethrow;
  } catch (_) {
    ref.invalidate(information);
    throw const _DmAgentCheckFailed();
  }
  final author = info.author;
  return info.addsAgentsToDm &&
      (author == null || !memberPubkeys.contains(author.toLowerCase()));
}
