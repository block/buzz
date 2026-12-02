import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import '../../shared/widgets/ios_message_create_button.dart';
import '../../shared/theme/buzz_icons.dart';
import '../../shared/theme/color_scheme.dart';
import '../../shared/widgets/anchored_popover_menu.dart';
import '../../shared/theme/mobile_appearance.dart';

class QueuedFollowUpRow extends StatelessWidget {
  const QueuedFollowUpRow({
    super.key,
    required this.text,
    this.status,
    this.sendAgain = false,
    this.departing = false,
    this.surfaceKey,
    required this.remove,
    required this.edit,
    required this.send,
  });
  static const transitionDuration = Duration(milliseconds: 120);
  final bool departing, sendAgain;
  final Key? surfaceKey;
  final String text;
  final String? status;
  final VoidCallback? remove, edit, send;

  @override
  Widget build(BuildContext context) {
    final sendLabel = sendAgain ? 'Send again' : 'Send now';
    final hasActions = send != null || edit != null || remove != null;
    final colors = Theme.of(context).colorScheme;
    final background = Theme.of(context).scaffoldBackgroundColor;
    // Desktop queue rows use the standard border (neutral-3 light, neutral-5 dark).
    final stroke = colors.brightness == Brightness.dark
        ? const Color(0xFF333333)
        : const Color(0xFFE8E8E8);
    final controlFill = colors.brightness == Brightness.dark
        ? darkColorScheme.surfaceContainerHigh
        : lightColorScheme.surfaceContainerLow;
    final duration = MediaQuery.disableAnimationsOf(context)
        ? Duration.zero
        : transitionDuration;
    final accent = ChatColors.of(context);
    Widget action(
      String label,
      IconData icon,
      VoidCallback? callback, {
      bool prominent = false,
    }) => SizedBox(
      width: 44,
      height: 48,
      child: IconButton(
        tooltip: label,
        onPressed: callback,
        padding: prominent
            ? const EdgeInsetsDirectional.only(end: 8)
            : EdgeInsets.zero,
        constraints: const BoxConstraints.tightFor(width: 44, height: 48),
        visualDensity: VisualDensity.standard,
        icon: Container(
          width: 32,
          height: 32,
          alignment: Alignment.center,
          decoration: BoxDecoration(
            shape: BoxShape.circle,
            color: !prominent
                ? controlFill
                : callback == null
                ? colors.outlineVariant
                : accent.outgoing,
          ),
          child: Icon(
            icon,
            size: 16,
            color: prominent ? accent.foreground : colors.onSurfaceVariant,
          ),
        ),
      ),
    );
    return Padding(
      padding: const EdgeInsets.only(bottom: 8),
      child: Align(
        alignment: AlignmentDirectional.centerEnd,
        child: LayoutBuilder(
          builder: (context, constraints) => ConstrainedBox(
            constraints: BoxConstraints(maxWidth: constraints.maxWidth * .85),
            child: CustomPaint(
              key: surfaceKey,
              foregroundPainter: departing ? null : _DashedOutline(stroke),
              child: AnimatedContainer(
                duration: duration,
                decoration: BoxDecoration(
                  color: departing ? accent.outgoing : background,
                  borderRadius: BorderRadius.circular(24),
                ),
                child: Padding(
                  padding: const EdgeInsetsDirectional.only(start: 16, end: 4),
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Flexible(
                        child: GestureDetector(
                          onTap: edit,
                          child: Padding(
                            padding: const EdgeInsets.symmetric(vertical: 8),
                            child: Column(
                              mainAxisSize: MainAxisSize.min,
                              crossAxisAlignment: CrossAxisAlignment.start,
                              children: [
                                Text(
                                  text,
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: Theme.of(context).textTheme.bodyMedium
                                      ?.copyWith(
                                        color: departing
                                            ? accent.foreground
                                            : colors.onSurfaceVariant,
                                      ),
                                ),
                                if (status != null)
                                  Text(
                                    status!,
                                    style: Theme.of(
                                      context,
                                    ).textTheme.labelSmall,
                                  ),
                              ],
                            ),
                          ),
                        ),
                      ),
                      const SizedBox(width: 4),
                      AnimatedOpacity(
                        opacity: departing ? 0 : 1,
                        duration: duration,
                        child: Row(
                          mainAxisSize: MainAxisSize.min,
                          children: [
                            if (defaultTargetPlatform == TargetPlatform.iOS)
                              SizedBox(
                                key: const ValueKey('queue-action-menu'),
                                width: 44,
                                height: 48,
                                child: Stack(
                                  alignment: Alignment.center,
                                  children: [
                                    Container(
                                      width: 32,
                                      height: 32,
                                      decoration: BoxDecoration(
                                        color: controlFill,
                                        shape: BoxShape.circle,
                                      ),
                                    ),
                                    IosMessageCreateButton(
                                      accessibilityLabel:
                                          'Queued message options',
                                      icon: 'more',
                                      destructiveIndices: const {2},
                                      iconSize: 16,
                                      width: 44,
                                      height: 48,
                                      enabled: hasActions,
                                      eagerGestures: false,
                                      foregroundColor: colors.onSurfaceVariant,
                                      actions: [
                                        (
                                          label: sendLabel,
                                          symbol: 'arrow.up',
                                          onPressed: send,
                                        ),
                                        (
                                          label: 'Edit',
                                          symbol: 'tabler-pencil',
                                          onPressed: edit,
                                        ),
                                        (
                                          label: 'Cancel',
                                          symbol: 'xmark',
                                          onPressed: remove,
                                        ),
                                      ],
                                    ),
                                  ],
                                ),
                              )
                            else
                              Builder(
                                builder: (anchor) => action(
                                  'Queued message options',
                                  BuzzIcons.ellipsis,
                                  !hasActions
                                      ? null
                                      : () async {
                                          final items = [
                                            (
                                              sendLabel,
                                              BuzzIcons.arrowUp,
                                              send,
                                            ),
                                            ('Edit', BuzzIcons.pencil, edit),
                                            ('Cancel', BuzzIcons.x, remove),
                                          ];
                                          final selection =
                                              await showAnchoredPopoverContent<
                                                int
                                              >(
                                                context: anchor,
                                                width: 216,
                                                alignment:
                                                    AnchoredPopoverAlignment
                                                        .end,
                                                color:
                                                    colors.surfaceContainerHigh,
                                                items: [
                                                  for (final (index, item)
                                                      in items.indexed)
                                                    Builder(
                                                      builder: (menuContext) =>
                                                          ListTile(
                                                            dense: true,
                                                            minTileHeight: 50,
                                                            leading: Icon(
                                                              item.$2,
                                                              size: 24,
                                                            ),
                                                            title: Text(
                                                              item.$1,
                                                            ),
                                                            enabled:
                                                                item.$3 != null,
                                                            onTap:
                                                                item.$3 == null
                                                                ? null
                                                                : () => Navigator.pop(
                                                                    menuContext,
                                                                    index,
                                                                  ),
                                                          ),
                                                    ),
                                                ],
                                              );
                                          if (anchor.mounted &&
                                              selection != null) {
                                            items[selection].$3?.call();
                                          }
                                        },
                                ),
                              ),
                            action(
                              sendLabel,
                              BuzzIcons.arrowUp,
                              send,
                              prominent: true,
                            ),
                          ],
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _DashedOutline extends CustomPainter {
  const _DashedOutline(this.color);
  final Color color;
  @override
  void paint(Canvas canvas, Size size) {
    final outline = Path()
      ..addRRect(
        RRect.fromRectAndRadius(
          (Offset.zero & size).deflate(.5),
          const Radius.circular(24),
        ),
      );
    final paint = Paint()
      ..color = color
      ..strokeWidth = 1
      ..style = PaintingStyle.stroke;
    for (final metric in outline.computeMetrics()) {
      for (double start = 0; start < metric.length; start += 6) {
        canvas.drawPath(metric.extractPath(start, start + 3), paint);
      }
    }
  }

  @override
  bool shouldRepaint(_DashedOutline oldDelegate) => oldDelegate.color != color;
}
