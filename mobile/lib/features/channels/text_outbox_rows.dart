import 'package:flutter/material.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/clipboard_utils.dart';
import '../../shared/outbox/text_outbox_store.dart';
import '../../shared/theme/theme.dart';
import '../../shared/widgets/confirmation_dialog.dart';
import '../../shared/widgets/feedback_snackbar.dart';
import 'text_outbox_provider.dart';

/// Keeps recoverable sends at the conversation tail while history reconnects.
/// A row stays until its event is in the timeline from the relay; delivery
/// never adds an optimistic bubble for it.
class TextOutboxRows extends ConsumerWidget {
  const TextOutboxRows({
    super.key,
    required this.scope,
    required this.channelId,
    required this.visibleEventIds,
    this.parentId,
    this.atBottom = false,
  });

  final TextOutboxScope scope;
  final String channelId;
  final String? parentId;
  final Iterable<String> visibleEventIds;

  /// Whether nothing below insets the system bars, as on a read-only route.
  final bool atBottom;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final bottom = atBottom ? MediaQuery.viewPaddingOf(context).bottom : 0.0;
    // The timeline scrolls beneath the dock, so the rows need a surface.
    Widget surface(Widget child) => DecoratedBox(
      decoration: BoxDecoration(
        border: Border(top: BorderSide(color: context.colors.outlineVariant)),
        color: context.colors.surface,
      ),
      child: child,
    );
    final state = ref.watch(textOutboxMessagesProvider(scope));
    if (state.hasError) {
      return surface(
        Padding(
          padding: const EdgeInsets.all(
            Grid.sm,
          ).copyWith(bottom: Grid.sm + bottom),
          child: Semantics(
            liveRegion: true,
            child: const Text('Couldn’t open saved sends.'),
          ),
        ),
      );
    }
    final saved = state.value;
    if (saved == null || saved.isEmpty) return const SizedBox.shrink();
    final shown = visibleEventIds.toSet();
    final rows = [
      for (final row in saved)
        if (row.draft.channelId == channelId &&
            row.draft.parentId == parentId &&
            !shown.contains(row.signedEvent?.id))
          row,
    ];
    if (rows.isEmpty) return const SizedBox.shrink();
    return surface(
      Semantics(
        label: 'Saved sends',
        container: true,
        explicitChildNodes: true,
        child: ConstrainedBox(
          constraints: BoxConstraints(
            maxHeight: MediaQuery.sizeOf(context).height * .35 + bottom,
          ),
          child: ListView.builder(
            primary: false,
            physics: const ClampingScrollPhysics(),
            shrinkWrap: true,
            padding: EdgeInsets.fromLTRB(Grid.md, 0, Grid.md, bottom),
            itemCount: rows.length,
            itemBuilder: (context, index) {
              final row = rows[index];
              return _QueuedMessageRow(
                key: ValueKey(row.id),
                row: row,
                scope: scope,
              );
            },
          ),
        ),
      ),
    );
  }
}

class _QueuedMessageRow extends ConsumerWidget {
  const _QueuedMessageRow({super.key, required this.row, required this.scope});

  final TextOutboxMessage row;
  final TextOutboxScope scope;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    Future<void> recover(Future<void> Function(TextOutboxStore) action) async {
      try {
        if (ref.read(textOutboxScopeProvider) == scope) {
          await action(ref.read(textOutboxStoreProvider));
        }
      } catch (_) {
        if (!context.mounted) return;
        ScaffoldMessenger.of(context).showFeedbackSnackBar(
          const SnackBar(content: Text('Couldn’t update the saved send.')),
          kind: ToastKind.error,
        );
      }
    }

    final label = switch (row.status) {
      TextOutboxStatus.pending => 'Pending',
      TextOutboxStatus.failed => 'Not sent',
      TextOutboxStatus.unconfirmed =>
        'Possibly sent. Check the chat before sending again.',
    };
    final retry = row.status == TextOutboxStatus.unconfirmed
        ? 'Send again'
        : 'Retry';
    // Each row repeats the same actions, so their names say which text.
    final preview = row.draft.text.trim().split('\n').first.characters;
    final named = preview.length > 40
        ? '${preview.take(40)}…'
        : preview.toString();
    Widget action(String name, VoidCallback onPressed) => TextButton(
      onPressed: onPressed,
      child: Text(name, semanticsLabel: '$name: $named'),
    );
    return Semantics(
      container: true,
      explicitChildNodes: true,
      child: Padding(
        padding: const EdgeInsets.symmetric(vertical: Grid.xs),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.end,
          children: [
            Text(row.draft.text, maxLines: 4, overflow: TextOverflow.ellipsis),
            Text(label, style: context.textTheme.labelSmall),
            if (row.status != TextOutboxStatus.pending)
              Wrap(
                alignment: WrapAlignment.end,
                children: [
                  action(
                    retry,
                    () => recover((store) => store.retry(scope, row.id)),
                  ),
                  action(
                    'Copy text',
                    () => copyToClipboard(context, row.draft.text),
                  ),
                  action('Discard', () async {
                    final confirmed = await showDestructiveConfirmation(
                      context: context,
                      title: 'Discard saved send?',
                      message: 'This removes the saved text from this device.',
                      confirmLabel: 'Discard',
                    );
                    if (context.mounted && confirmed) {
                      await recover((store) => store.discard(scope, row.id));
                    }
                  }),
                ],
              ),
          ],
        ),
      ),
    );
  }
}
