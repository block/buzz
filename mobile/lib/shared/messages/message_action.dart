/// Advisory presentation on an ordinary signed kind:9 event.
const messageTreatmentTag = 'treatment';

/// Only one exact supported tag activates narration; text alone never does.
String? messageAction(String content, List<List<String>> tags) {
  final treatments = tags
      .where((tag) => tag.isNotEmpty && tag[0] == messageTreatmentTag)
      .toList();
  return treatments.length == 1 &&
          treatments.single.length == 2 &&
          treatments.single[1] == 'action' &&
          content.trim().isNotEmpty
      ? content
      : null;
}

/// Expands a newly authored command to readable fallback prose. The author is
/// captured at send time; readers must never reverse-parse their name from it.
String? expandMessageAction(String content, String displayName) {
  if (!content.startsWith('/me ')) return null;
  final action = content.substring(4).trim();
  if (action.isEmpty) return null;
  final name = displayName
      .replaceAll(RegExp(r'[\r\n]+'), ' ')
      .replaceAllMapped(RegExp(r'[!-/:-@\[-`{-~]'), (m) => '\\${m[0]}');
  return '$name $action';
}
