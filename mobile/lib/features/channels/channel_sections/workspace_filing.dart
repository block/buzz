part of 'workspace_layout.dart';

/// Changes one filing in the verified relay payload, retaining desktop-only
/// fields and preserving the compact representation for large workspaces.
String workspaceFilingPayload(
  String plaintext,
  String channelId,
  String? target,
  ChannelSectionStore team,
  MeGroups? solo,
) {
  final wire = _object(jsonDecode(plaintext));
  final record = WorkspaceRecord.fromJson(wire);
  final layout = effectiveWorkspaceLayout(
    unified: record,
    team: team,
    solo: solo,
  );
  final data = Map.of(WorkspaceRecord._expand(wire));
  final sections = List.of(data['sections'] as List);
  final assignments = Map.of(record._assignments);
  final before = _originKeys(sections, assignments);
  final origins = <String>{};
  if (data.containsKey('unifiedOnly')) {
    final encoded = data.remove('unifiedOnly');
    if (encoded is! String) {
      throw const FormatException('Invalid workspace provenance');
    }
    final bytes = base64.decode(base64.normalize(encoded));
    if (bytes.length != (before.length + 7) ~/ 8 ||
        base64.encode(bytes).replaceAll('=', '') != encoded ||
        (before.length % 8 != 0 && bytes.last >> (before.length % 8) != 0)) {
      throw const FormatException('Invalid workspace provenance');
    }
    for (var i = 0; i < before.length; i++) {
      if (bytes[i ~/ 8] & (1 << (i % 8)) != 0) origins.add(before[i]);
    }
  }
  final present = record._sections.map((s) => s.id).toSet();
  final templates = {
    if (data['legacyTemplates'] != null) ..._object(data['legacyTemplates']),
  };
  for (final section in layout.sections) {
    if (present.contains(section.id)) continue;
    sections.add({
      'id': section.id,
      'name': section.name,
      'order': section.order,
      if (section.icon != null) 'icon': section.icon,
    });
    final template = solo?.groups
        .where((g) => g['id'] == section.id)
        .firstOrNull?['defaultTemplateId'];
    if (template is String && template.isNotEmpty) {
      templates[section.id] = template;
    }
  }
  if (templates.isNotEmpty) data['legacyTemplates'] = templates;
  // Leave other fallback filings in their own register. Copying one here
  // would shadow a later legacy move, even when the unified CAS succeeds.
  final legacy = legacyWorkspaceLayout(team, solo ?? const MeGroups());
  for (final section in legacy.sections) {
    origins.remove('s:${section.id}');
  }
  for (final id in legacy.assignments.keys) {
    origins.remove('a:$id');
  }
  final unfiled = {...record._unfiled};
  if (target == null) {
    final previous = assignments.remove(channelId);
    final legacyTarget = legacy.assignments[channelId];
    if (!record._legacyImportClosed &&
        ((previous != null &&
                !origins.contains('a:$channelId') &&
                !record._removedSections.contains(previous)) ||
            (legacyTarget != null &&
                !record._removedSections.contains(legacyTarget)))) {
      unfiled.add(channelId);
    }
  } else {
    if (layout.section(target) == null) {
      throw WorkspaceUnavailable();
    }
    if (!record._legacyImportClosed &&
        !assignments.containsKey(channelId) &&
        !unfiled.contains(channelId) &&
        !legacy.assignments.containsKey(channelId)) {
      origins.add('a:$channelId');
    }
    if (solo?.assignments.containsKey(channelId) == true ||
        team.assignments.containsKey(channelId)) {
      origins.remove('a:$channelId');
    }
    assignments[channelId] = target;
  }
  data['sections'] = sections;
  data['assignments'] = assignments;
  data.remove('unfiled');
  if (unfiled.isNotEmpty) data['unfiled'] = unfiled.toList();
  final after = _originKeys(sections, assignments);
  final bits = List.filled((after.length + 7) ~/ 8, 0);
  for (var i = 0; i < after.length; i++) {
    if (origins.contains(after[i])) bits[i ~/ 8] |= 1 << (i % 8);
  }
  if (bits.any((b) => b != 0)) {
    data['unifiedOnly'] = base64.encode(bits).replaceAll('=', '');
  }
  final exceedsLimit = utf8.encode(jsonEncode(data)).length > 128 * 1024;
  if (wire.containsKey('filings') || exceedsLimit) {
    data.remove('assignments');
    final filings = <String, List<String>>{};
    for (final e in assignments.entries) {
      (filings[e.value] ??= []).add(_packWorkspaceId(e.key));
    }
    data['filings'] = filings;
    if ((wire.containsKey('packedUnfiled') || exceedsLimit) &&
        unfiled.isNotEmpty) {
      data.remove('unfiled');
      data['packedUnfiled'] = unfiled.map(_packWorkspaceId).toList();
    }
  }
  WorkspaceRecord.fromJson(data);
  final result = jsonEncode(data);
  if (utf8.encode(result).length > 128 * 1024) {
    throw StateError('Saved workspaces exceed the storage limit.');
  }
  return result;
}

List<String> _originKeys(
  List<dynamic> sections,
  Map<String, String> assignments,
) => [
  ...(sections.map((s) => 's:${s['id']}').toList()..sort()),
  ...(assignments.keys.map((id) => 'a:$id').toList()..sort()),
];

String _packWorkspaceId(String id) {
  if (WorkspaceRecord._hexId.hasMatch(id)) {
    final bytes = [
      for (var i = 0; i < id.length; i += 2)
        int.parse(id.substring(i, i + 2), radix: 16),
    ];
    return '~${base64.encode(bytes).replaceAll('=', '')}';
  }
  return id.startsWith('~') ? '~$id' : id;
}

class WorkspaceUnavailable extends StateError {
  WorkspaceUnavailable() : super('This workspace is no longer available.');
}
