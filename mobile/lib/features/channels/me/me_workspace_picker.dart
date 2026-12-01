import 'package:flutter/material.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../../shared/me/me_sync.dart';
import '../channel_sections/channel_sections_provider.dart';
import '../../../shared/me/me_recovery.dart';
import 'me_recovery_dialog.dart';
import 'me_settings_sheet.dart';
import '../../../shared/theme/buzz_icons.dart';
import '../../../shared/widgets/feedback_snackbar.dart';
import '../../../shared/widgets/frosted_app_bar.dart';
import '../../../shared/widgets/modal_presentation.dart';
import '../../../shared/widgets/app_list.dart';
import '../../../shared/widgets/app_list_card.dart';

/// The workspace control shared by draft and existing Solo conversations.
({
  Widget action,
  IosNavigationAction nativeAction,
  bool busy,
  String name,
  Future<void> Function({MeSettingsPresenter? present})? openPicker,
})
useMeWorkspace(
  BuildContext context,
  WidgetRef ref, {
  required bool enabled,
  String? channelId,
  String? selected,
  ValueChanged<String?>? onSelected,
  bool locked = false,
}) {
  final busy = useState(false);
  final sync = enabled ? ref.watch(meSyncProvider) : null;
  final groupState = enabled ? ref.watch(meGroupsProvider) : null;
  final groups = groupState?.value;
  final unified = enabled
      ? ref.watch(channelSectionsProvider.select((s) => !s.editable))
      : false;
  final supported =
      !unified ||
      ref.watch(channelSectionsProvider.select((s) => s.supportsFiling));
  final pending =
      unified &&
      channelId != null &&
      ref.watch(
        channelSectionsProvider.select(
          (s) => s.pendingFilings.contains(channelId),
        ),
      );
  final error = unified
      ? ref.watch(
          channelSectionsProvider.select((s) => s.filingErrors[channelId]),
        )
      : null;
  final layout = unified ? ref.watch(sidebarLayoutProvider) : null;
  final current = channelId == null
      ? selected
      : (layout?.assignments ?? groups?.assignments)?[channelId];
  final choices = layout == null
      ? [
          for (final g in groups?.groups ?? <Map<String, dynamic>>[])
            (id: g['id'] as String, name: g['name'] as String),
        ]
      : [for (final s in layout.sections) (id: s.id, name: s.name)];
  final name = choices.where((s) => s.id == current).firstOrNull?.name;
  final label = current == null
      ? 'Choose workspace'
      : 'Workspace: ${name ?? "Unavailable workspace"}';
  Future<void> choose(String picked) async {
    // Read now: a menu opened before the unified record arrived is stale.
    if (sync == null ||
        busy.value ||
        (unified && !ref.read(channelSectionsProvider).supportsFiling) ||
        unified == ref.read(channelSectionsProvider).editable) {
      return;
    }
    if (!unified && picked == '+reload') {
      ref.invalidate(meGroupsProvider);
      return;
    }
    busy.value = true;
    try {
      sync.check();
      final project = picked.isEmpty ? null : picked;
      if (unified && project == current && !pending) return;
      if (channelId == null) {
        onSelected?.call(project);
      } else if (unified) {
        await ref
            .read(channelSectionsProvider.notifier)
            .fileSoloChat(channelId, project, current);
      } else {
        await sync.update(
          mayFile: () => ref.read(channelSectionsProvider).editable,
          (groups) => groups.place(
            channelId,
            group: project,
            clearGroup: project == null,
          ),
        );
      }
    } catch (error) {
      if (context.mounted && error is MeRecoveryConflict) {
        await offerMeRecovery(context, sync);
      } else if (context.mounted) {
        ScaffoldMessenger.of(context).showFeedbackSnackBar(
          SnackBar(
            content: Text(error.toString().replaceFirst('Bad state: ', '')),
          ),
          kind: ToastKind.error,
        );
      }
    } finally {
      if (context.mounted) busy.value = false;
    }
  }

  final available =
      enabled &&
      supported &&
      !locked &&
      !busy.value &&
      (unified || groups != null || groupState?.hasError == true);
  return (
    busy: busy.value,
    name:
        error ??
        (pending
            ? 'Workspace change pending'
            : current == null
            ? 'No workspace'
            : name ?? 'Unavailable workspace'),
    openPicker: !available
        ? null
        : ({MeSettingsPresenter? present}) async {
            Widget content(ValueChanged<String> onSelected) => Material(
              color: Colors.transparent,
              child: SafeArea(
                child: SingleChildScrollView(
                  child: AppListCard.sheet(
                    children: [
                      AppListRow(
                        title: 'No Workspace',
                        trailing: current == null
                            ? const Icon(BuzzIcons.check)
                            : null,
                        onTap: () => onSelected(''),
                      ),
                      for (final group in choices)
                        AppListRow(
                          title: group.name,
                          trailing: current == group.id
                              ? const Icon(BuzzIcons.check)
                              : null,
                          onTap: () => onSelected(group.id),
                        ),
                      if (!unified && groupState?.hasError == true)
                        AppListRow(
                          title: 'Reload workspaces',
                          onTap: () => onSelected('+reload'),
                        ),
                    ],
                  ),
                ),
              ),
            );
            final picked = present != null
                ? await present('Workspace', content)
                : await showBuzzModalBottomSheet<String>(
                    context: context,
                    title: 'Workspace',
                    showDragHandle: true,
                    builder: (sheetContext) =>
                        content((value) => Navigator.pop(sheetContext, value)),
                  );
            if (picked != null && context.mounted) await choose(picked);
          },
    action: PopupMenuButton<String>(
      key: const ValueKey('me-workspace-button'),
      tooltip: label,
      enabled: available,
      icon: const Icon(BuzzIcons.folder),
      onSelected: choose,
      itemBuilder: (_) => [
        CheckedPopupMenuItem(
          value: '',
          checked: current == null,
          child: const Text('No Workspace'),
        ),
        for (final group in choices)
          CheckedPopupMenuItem(
            value: group.id,
            checked: current == group.id,
            child: Text(group.name),
          ),
        if (!unified && groupState?.hasError == true)
          const PopupMenuItem(
            value: '+reload',
            child: Text('Reload workspaces'),
          ),
      ],
    ),
    nativeAction: IosNavigationAction(
      label: label,
      icon: BuzzIcons.folder,
      sharesBackground: false,
      children: !available
          ? const []
          : [
              IosNavigationAction(
                label: 'No Workspace',
                selected: current == null,
                onPressed: () => choose(''),
              ),
              for (final group in choices)
                IosNavigationAction(
                  label: group.name,
                  selected: current == group.id,
                  onPressed: () => choose(group.id),
                ),
              if (!unified && groupState?.hasError == true)
                IosNavigationAction(
                  label: 'Reload workspaces',
                  onPressed: () => choose('+reload'),
                ),
            ],
    ),
  );
}
