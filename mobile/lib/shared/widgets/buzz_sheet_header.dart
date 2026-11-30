import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:buzz/shared/theme/buzz_icons.dart';

import '../theme/theme.dart';
import 'buzz_navigation_metrics.dart';
import 'duo_toolbar.dart';
import 'ios_glass_navigation_button.dart';

/// A titled sheet header with balanced actions and an exactly centered title.
class BuzzSheetHeader extends StatelessWidget {
  const BuzzSheetHeader({
    super.key,
    this.title,
    this.titleKey,
    this.leading,
    this.trailing,
    this.onClose,
    this.closeControlSize = 40,
    this.showDragHandle = false,
  });

  final String? title;
  final Key? titleKey;
  final Widget? leading;
  final Widget? trailing;

  /// Overrides route dismissal while retaining the standard close control.
  final VoidCallback? onClose;
  final bool showDragHandle;
  final double closeControlSize;

  @override
  Widget build(BuildContext context) {
    final header = Padding(
      padding: const EdgeInsets.only(
        top: Grid.xxs,
        left: Grid.gutter,
        right: Grid.gutter,
        bottom: Grid.xs,
      ),
      child: SizedBox(
        height: buzzNavigationRowHeight,
        child: Stack(
          alignment: Alignment.topCenter,
          children: [
            if (showDragHandle) const _SheetDragHandle(),
            if (title case final title?)
              Positioned(
                left: 64,
                right: 64,
                bottom: 0,
                height: Theme.of(context).platform == TargetPlatform.android
                    ? Grid.xl
                    : buzzNavigationActionSize,
                child: Center(
                  child: Text(
                    title,
                    key: titleKey ?? const ValueKey('buzz-sheet-title'),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    textAlign: TextAlign.center,
                    style: context.textTheme.titleSmall?.copyWith(
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                ),
              ),
            if (trailing != null || !DuoSheetCloseScope.of(context))
              Align(
                alignment: Alignment.bottomRight,
                child:
                    trailing ??
                    _SheetCloseButton(
                      onClose: onClose,
                      controlSize: closeControlSize,
                    ),
              ),
            if (leading case final leading?)
              Align(alignment: Alignment.bottomLeft, child: leading),
          ],
        ),
      ),
    );
    return Theme.of(context).platform == TargetPlatform.android
        ? IconButtonTheme(
            data: IconButtonThemeData(
              style: androidNavigationButtonStyle(context),
            ),
            child: header,
          )
        : header;
  }
}

class _SheetCloseButton extends StatelessWidget {
  const _SheetCloseButton({this.onClose, required this.controlSize});
  final double controlSize;
  final VoidCallback? onClose;

  @override
  Widget build(BuildContext context) {
    void closeSheet() {
      unawaited(HapticFeedback.lightImpact());
      if (onClose != null) {
        onClose!();
      } else {
        Navigator.of(context).pop();
      }
    }

    if (Theme.of(context).platform == TargetPlatform.iOS) {
      return IosGlassNavigationButton(
        key: const ValueKey('buzz-sheet-ios-glass-close'),
        icon: IosGlassNavigationIcon.close,
        semanticLabel: 'Close sheet',
        onPressed: closeSheet,
        width: buzzNavigationActionSize,
        height: buzzNavigationActionSize,
        controlSize: controlSize,
        foregroundColor: context.colors.primary,
      );
    }

    return SizedBox.square(
      dimension: Theme.of(context).platform == TargetPlatform.android
          ? Grid.xl
          : buzzNavigationActionSize,
      child: IconButton(
        tooltip: 'Close sheet',
        onPressed: closeSheet,
        style: IconButton.styleFrom(
          padding: EdgeInsets.zero,
          side: context.navigationControlStroke,
          backgroundColor: context.colors.surfaceContainerHighest,
          foregroundColor: context.colors.primary,
          shape: Theme.of(context).platform == TargetPlatform.android
              ? const CircleBorder()
              : RoundedRectangleBorder(
                  borderRadius: BorderRadius.circular(Radii.dialog),
                ),
        ),
        icon: const Icon(BuzzIcons.x, size: 24),
      ),
    );
  }
}

class _SheetDragHandle extends StatelessWidget {
  const _SheetDragHandle();

  @override
  Widget build(BuildContext context) {
    return Semantics(
      label: MaterialLocalizations.of(context).modalBarrierDismissLabel,
      container: true,
      button: true,
      onTap: () => Navigator.of(context).pop(),
      child: Container(
        key: const ValueKey('buzz-sheet-drag-handle'),
        width: 32,
        height: 4,
        decoration: BoxDecoration(
          color: context.colors.onSurfaceVariant.withValues(alpha: 0.4),
          borderRadius: BorderRadius.circular(Radii.full),
        ),
      ),
    );
  }
}
