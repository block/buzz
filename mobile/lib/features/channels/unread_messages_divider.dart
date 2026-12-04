import 'package:flutter/material.dart';

import '../../shared/theme/theme.dart';

/// Marks where unread messages began when the conversation opened.
class UnreadMessagesDivider extends StatelessWidget {
  const UnreadMessagesDivider({super.key});

  @override
  Widget build(BuildContext context) {
    final accent = ChatColors.of(context).outgoing;
    // Chat fills can be too light or dark to use as text on the timeline.
    final labelColor = Color.lerp(accent, context.colors.onSurface, .5);
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: Grid.xs),
      child: LayoutBuilder(
        builder: (context, constraints) => Row(
          children: [
            Expanded(child: Divider(color: accent, thickness: 1)),
            const SizedBox(width: Grid.xs),
            ConstrainedBox(
              constraints: BoxConstraints(maxWidth: constraints.maxWidth * .6),
              child: Text(
                'New messages',
                textAlign: TextAlign.center,
                style: context.textTheme.labelMedium?.copyWith(
                  color: labelColor,
                ),
              ),
            ),
            const SizedBox(width: Grid.xs),
            Expanded(child: Divider(color: accent, thickness: 1)),
          ],
        ),
      ),
    );
  }
}
