import '../../shared/identity_names/identity_names.dart';
import '../../shared/utils/string_utils.dart';
import 'channel.dart';

const int _dmParticipantPreviewLimit = 3;

bool isGenericDmChannelName(String name) {
  final normalized = name.trim().toLowerCase();
  if (normalized.isEmpty ||
      normalized == 'dm' ||
      normalized == 'direct message' ||
      normalized == 'direct messages') {
    return true;
  }
  return RegExp(r'^group dm\s*(\(\d+\))?$').hasMatch(normalized);
}

String formatDmParticipantDisplayName(List<String> displayNames) {
  final visible = displayNames.take(_dmParticipantPreviewLimit).toList();
  final hiddenCount = displayNames.length - visible.length;
  return hiddenCount > 0
      ? [...visible, '+$hiddenCount more'].join(', ')
      : visible.join(', ');
}

/// Contextual participant labels for a DM: its participants are the whole
/// comparison context, and relay participant names are fallbacks.
IdentityNames dmParticipantNames(Channel channel, IdentityNameSources names) =>
    names.scope(
      channel.participantPubkeys,
      fallbackNames: {
        for (var index = 0; index < channel.participantPubkeys.length; index++)
          if (index < channel.participants.length)
            channel.participantPubkeys[index]: channel.participants[index],
      },
    );

/// Who a DM's name lists, by lowercase key: the others, its people only
/// unless no other person is in it, or everyone in a self-DM. Its avatar
/// shows the one it lists, or counts them. Without [participantNames],
/// everyone counts as a person.
List<String> dmNamedPubkeys(
  Channel channel, {
  String? currentPubkey,
  IdentityNames? participantNames,
}) {
  final all = [for (final key in channel.participantPubkeys) key.toLowerCase()];
  final current = currentPubkey?.toLowerCase();
  final others = all.where((key) => key != current).toList();
  // A profile not loaded yet counts as a person until it says otherwise.
  final people = others
      .where((key) => participantNames?.isAgent(key) != true)
      .toList();
  final named = people.isNotEmpty ? people : others;
  return named.isNotEmpty ? named : all;
}

/// The DM's display label. With [names], participant labels follow the
/// contextual identity-name policy, so namesakes stay distinguishable, and
/// agents are left out unless no other person is in the DM. "+N more"
/// counts people only; member counts and lists still include agents.
String resolveDmChannelDisplayLabel(
  Channel channel, {
  String? currentPubkey,
  IdentityNameSources? names,
}) {
  if (!channel.isDm || !isGenericDmChannelName(channel.name)) {
    return channel.name;
  }

  final participantNames = names == null
      ? null
      : dmParticipantNames(channel, names);
  final labelOf = <String, String>{};
  for (var index = 0; index < channel.participantPubkeys.length; index++) {
    labelOf.putIfAbsent(
      channel.participantPubkeys[index].toLowerCase(),
      () =>
          participantNames?.labelFor(channel.participantPubkeys[index]) ??
          (index < channel.participants.length
              ? channel.participants[index]
              : shortPubkey(channel.participantPubkeys[index])),
    );
  }
  final labels = <String>{
    for (final key in dmNamedPubkeys(
      channel,
      currentPubkey: currentPubkey,
      participantNames: participantNames,
    ))
      labelOf[key]!,
  }.toList();

  return labels.isNotEmpty
      ? formatDmParticipantDisplayName(labels)
      : channel.name;
}

/// Avatar initial for the DM's visible counterpart.
///
/// Mirrors [resolveDmChannelDisplayLabel]'s participant selection: the
/// first participant that is not [currentPubkey], since member order does
/// not guarantee the counterpart is listed first — otherwise the avatar
/// could identify the current user while the label beside it identifies
/// the counterpart. When every participant is the current user (a
/// self-DM), the label names the current user too, so the avatar keys off
/// that same first participant instead of its label's first character.
///
/// A resolved display name keeps its name-derived initial. A label that
/// fell back to the compact npub form of the participant's key is keyed to
/// the hex public key instead — the npub form starts with `npub1`, so every
/// unnamed participant would otherwise render `N`.
///
/// [face], one of [dmNamedPubkeys], picks that participant instead.
String dmAvatarInitial(Channel channel, {String? currentPubkey, String? face}) {
  final normalizedCurrent = currentPubkey?.toLowerCase();
  final picked = face == null
      ? -1
      : channel.participantPubkeys.indexWhere(
          (key) => key.toLowerCase() == face.toLowerCase(),
        );
  var index = picked < 0 ? 0 : picked;
  while (picked < 0 &&
      normalizedCurrent != null &&
      index < channel.participantPubkeys.length &&
      channel.participantPubkeys[index].toLowerCase() == normalizedCurrent) {
    index++;
  }

  if (index >= channel.participantPubkeys.length) {
    // No participant pubkeys (labels only): fall back to the first
    // participant label, like the channel label does when the non-self
    // list is empty.
    if (channel.participantPubkeys.isEmpty) {
      final label = channel.participants.isNotEmpty
          ? channel.participants.first
          : '';
      return label.isNotEmpty ? label[0].toUpperCase() : '?';
    }
    // Keys exist but every participant is the current user (a self-DM):
    // the label names the current user, so key the avatar to that same
    // first participant with the shared provenance rule below — the hex
    // key for a compact npub label, the authored name otherwise.
    index = 0;
  }

  final pubkey = channel.participantPubkeys[index];
  final label = index < channel.participants.length
      ? channel.participants[index]
      : shortPubkey(pubkey);
  if (pubkey.isNotEmpty && label == shortPubkey(pubkey)) {
    return pubkey[0].toUpperCase();
  }
  return label.isNotEmpty ? label[0].toUpperCase() : '?';
}

/// Sorts by the visible label, resolving each label only once per invocation.
List<Channel> sortDmChannelsByDisplayLabel(
  Iterable<Channel> channels, {
  String? currentPubkey,
  IdentityNameSources? names,
}) {
  // Keep sort keys local: the next call must reflect current viewer, channel
  // participants, and community profile/owner names.
  final sorted = [
    for (final channel in channels)
      (
        channel: channel,
        label: resolveDmChannelDisplayLabel(
          channel,
          currentPubkey: currentPubkey,
          names: names,
        ).toLowerCase(),
      ),
  ];
  sorted.sort((left, right) {
    final labelCompare = left.label.compareTo(right.label);
    if (labelCompare != 0) return labelCompare;
    return left.channel.id.compareTo(right.channel.id);
  });
  return [for (final entry in sorted) entry.channel];
}
