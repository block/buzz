import 'dart:convert';
import 'dart:io';

import 'package:buzz/features/channels/channel_sections/channel_sections_storage.dart';
import 'package:buzz/features/channels/channel_sections/workspace_layout.dart';
import 'package:buzz/shared/me/me_groups.dart';
import 'package:flutter_test/flutter_test.dart';

/// Vectors produced by desktop's own sidebar code (block/buzz-app #3791):
/// the record decoder, legacy merge, import fallback and section order.
void main() {
  final fixture =
      jsonDecode(
            File(
              'test/fixtures/workspace_layout_desktop.json',
            ).readAsStringSync(),
          )
          as Map<String, dynamic>;

  for (final raw in fixture['cases'] as List) {
    final c = raw as Map<String, dynamic>;
    test('matches desktop: ${c['name']}', () {
      final solo = c['solo'] as Map<String, dynamic>?;
      final layout = effectiveWorkspaceLayout(
        unified: c.containsKey('unified')
            ? WorkspaceRecord.fromJson(c['unified'])
            : null,
        team: ChannelSectionStore.fromJson(c['team'] as Map<String, dynamic>),
        solo: solo == null
            ? null
            : MeGroups(
                groups: [
                  for (final group in solo['groups'] as List)
                    Map<String, dynamic>.from(group as Map),
                ],
                assignments: Map<String, String>.from(
                  solo['assignments'] as Map,
                ),
              ),
      );
      final expected = c['expected'] as Map<String, dynamic>;

      expect([
        for (final section in layout.sections)
          {
            'id': section.id,
            'name': section.name,
            if (section.icon != null) 'icon': section.icon,
          },
      ], expected['sections']);
      expect(layout.assignments, expected['assignments']);
      expect(layout.sectionKeys, expected['sectionKeys']);
    });
  }

  test(
    'moving and unfiling preserve compact desktop metadata and legacy suppression',
    () {
      const team = ChannelSectionStore();
      const solo = MeGroups(
        groups: [
          {'id': 'a', 'name': 'A'},
        ],
        assignments: {'~chat': 'a'},
      );
      final wire = jsonEncode({
        'version': 1,
        'sections': [
          {'id': 'a', 'name': 'A', 'order': 0},
          {'id': 'b', 'name': 'B', 'order': 1},
        ],
        'sectionOrder': ['group:b', 'group:a'],
        'filings': {
          'a': ['~~chat', 'z'],
        },
        'unifiedOnly': 'CA',
        'legacyTemplates': {'a': 'template'},
      });
      final moved = workspaceFilingPayload(wire, '~chat', 'b', team, solo);
      expect(jsonDecode(moved)['filings'], {
        'a': ['z'],
        'b': ['~~chat'],
      });
      final removed = workspaceFilingPayload(moved, '~chat', null, team, solo);
      final value = jsonDecode(removed);
      expect(value['unfiled'], ['~chat']);
      expect(value['legacyTemplates'], {'a': 'template'});
      expect(value['sectionOrder'], ['group:b', 'group:a']);
      expect(value.containsKey('unifiedOnly'), false);
      expect(
        WorkspaceRecord.decode(
          removed,
        ).resolve(legacyWorkspaceLayout(team, solo)).assignments,
        {'z': 'a'},
      );
    },
  );
  test(
    'a move materializes every imported workspace and preserves its order',
    () {
      const solo = MeGroups(
        groups: [
          {'id': 'first', 'name': 'First'},
          {'id': 'last', 'name': 'Last'},
        ],
      );
      const team = ChannelSectionStore();
      final initial = jsonEncode({
        'version': 1,
        'sections': [],
        'assignments': {},
        'sectionOrder': [],
      });
      final moved = workspaceFilingPayload(initial, 'chat', 'last', team, solo);
      expect(jsonDecode(moved)['sections'].map((s) => s['id']), [
        'first',
        'last',
      ]);
      final removed = workspaceFilingPayload(moved, 'chat', null, team, solo);
      expect(jsonDecode(removed).containsKey('unfiled'), false);
      final later = WorkspaceLayout.project(
        [const WorkspaceSection(id: 'first', name: 'First', order: 0)],
        {'chat': 'first'},
      );
      expect(
        WorkspaceRecord.decode(removed).resolve(later).assignments['chat'],
        'first',
      );
    },
  );
  test('a fallback filing stays movable by an older client', () {
    const team = ChannelSectionStore();
    final initial = jsonEncode({
      'version': 1,
      'sections': [
        {'id': 'a', 'name': 'A', 'order': 0},
      ],
      'sectionOrder': [],
      'assignments': {},
    });
    final moved = workspaceFilingPayload(initial, 'phone', 'a', team, null);
    final withLegacy = workspaceFilingPayload(
      moved,
      'second',
      'a',
      team,
      const MeGroups(
        groups: [
          {'id': 'a', 'name': 'A'},
        ],
        assignments: {'phone': 'a', 'third': 'a'},
      ),
    );
    expect(jsonDecode(withLegacy)['assignments'], {
      'phone': 'a',
      'second': 'a',
    });
    final removed = workspaceFilingPayload(
      withLegacy,
      'phone',
      null,
      team,
      null,
    );
    expect(jsonDecode(removed)['unfiled'], ['phone']);
    final withoutLegacy = workspaceFilingPayload(
      moved,
      'phone',
      null,
      team,
      null,
    );
    expect(jsonDecode(withoutLegacy).containsKey('unfiled'), false);
  });
  for (final raw in fixture['invalid'] as List) {
    final c = raw as Map<String, dynamic>;
    test('rejects what desktop rejects: ${c['name']}', () {
      expect(
        () => WorkspaceRecord.fromJson(c['unified']),
        throwsFormatException,
      );
    });
  }
}
