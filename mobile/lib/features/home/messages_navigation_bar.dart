import 'dart:async';

import '../../shared/widgets/navigation_button_surface.dart';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:flutter_svg/flutter_svg.dart';

import '../../shared/theme/theme.dart';
import '../../shared/theme/buzz_icons.dart';
import '../../shared/widgets/buzz_navigation_metrics.dart';
import '../../shared/widgets/duo_toolbar.dart';
import '../../shared/widgets/ios_message_create_button.dart';

bool _reduceShortcutMotion(BuildContext context) =>
    MediaQuery.disableAnimationsOf(context) ||
    (defaultTargetPlatform == TargetPlatform.iOS &&
        View.of(context).platformDispatcher.accessibilityFeatures.reduceMotion);

enum MobileTab { messages, home }

const _nativeTabWidth = 192.0;
// UIKit insets the glass capsule by 20 points on each side.
const _navigationWidth = _nativeTabWidth - 40;

/// Primary mobile navigation and the separate creation menu.
class MessagesNavigationBar extends HookWidget {
  const MessagesNavigationBar({
    super.key,
    required this.onSearch,
    required this.selectedTab,
    required this.selectTab,
    required this.creationActions,
    this.axis = Axis.horizontal,
  });
  final MobileTab selectedTab;
  final ValueChanged<MobileTab> selectTab;
  final Axis axis;
  final VoidCallback onSearch;
  final List<({String label, String symbol, VoidCallback? onPressed})>
  creationActions;

  @override
  Widget build(BuildContext context) {
    final menuOpen = useState(false);
    if (axis == Axis.vertical) {
      final diameter = isCompactDuoWindow(context)
          ? duoCoverRailActionSize
          : 56.0;
      return SizedBox(
        width: 256,
        height: 3 * diameter + Grid.xs * 2,
        child: Stack(
          clipBehavior: Clip.none,
          children: [
            Positioned(
              right: 0,
              child: IosMessageCreateButton(
                key: const ValueKey('vertical-create-menu'),
                mergingNavigation: true,
                navigationAxis: Axis.vertical,
                onMenuVisibilityChanged: (visible) => menuOpen.value = visible,
                actions: creationActions,
                dividerBefore: const {3},
                accessibilityLabel: 'New',
                width: diameter,
                height: 3 * diameter + Grid.xs * 2,
                plain: false,
              ),
            ),
            Positioned(
              right: 0,
              top: 0,
              width: diameter,
              height: diameter + Grid.xs / 2,
              child: ClipRect(
                child: Align(
                  alignment: Alignment.topCenter,
                  child: _MenuNudge(
                    axis: Axis.vertical,
                    offset: menuOpen.value ? diameter + Grid.xs : 0,
                    menuOpen: menuOpen.value,
                    alignment: Alignment.center,
                    child: _search(context, diameter),
                  ),
                ),
              ),
            ),
          ],
        ),
      );
    }
    Widget tab(
      String label,
      IconData icon,
      String filledAsset,
      MobileTab destination,
    ) {
      final selected = selectedTab == destination;
      void select() {
        if (selected) return;
        unawaited(HapticFeedback.selectionClick());
        selectTab(destination);
      }

      return Semantics(
        label: label,
        selected: selected,
        button: true,
        onTap: select,
        child: InkWell(
          excludeFromSemantics: true,
          borderRadius: BorderRadius.circular(Radii.full),
          onTap: select,
          child: SizedBox(
            width: 64,
            height: 48,
            child: Center(
              child: selected
                  ? SvgPicture.asset(
                      filledAsset,
                      width: 24,
                      height: 24,
                      colorFilter: ColorFilter.mode(
                        IconTheme.of(context).color!,
                        BlendMode.srcIn,
                      ),
                      excludeFromSemantics: true,
                    )
                  : Icon(icon, size: 24),
            ),
          ),
        ),
      );
    }

    if (defaultTargetPlatform == TargetPlatform.iOS) {
      return SizedBox(
        width: _navigationWidth,
        height: 56,
        child: OverflowBox(
          alignment: Alignment.center,
          minWidth: _nativeTabWidth,
          maxWidth: _nativeTabWidth,
          child: _IosHomeTabs(selected: selectedTab, onSelect: selectTab),
        ),
      );
    }
    return NavigationButtonSurface(
      capsule: true,
      child: Material(
        type: MaterialType.transparency,
        child: Padding(
          padding: const EdgeInsets.all(4),
          child: Stack(
            children: [
              Positioned.fill(
                child: AnimatedAlign(
                  alignment: selectedTab == MobileTab.home
                      ? AlignmentDirectional.centerStart
                      : AlignmentDirectional.centerEnd,
                  duration: _reduceShortcutMotion(context)
                      ? Duration.zero
                      : const Duration(milliseconds: 180),
                  curve: Curves.easeOutCubic,
                  child: FractionallySizedBox(
                    widthFactor: 0.5,
                    heightFactor: 1,
                    child: DecoratedBox(
                      decoration: ShapeDecoration(
                        shape: const StadiumBorder(),
                        color: context.colors.onSurface.withValues(alpha: 0.1),
                      ),
                    ),
                  ),
                ),
              ),
              Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  tab(
                    'Home',
                    BuzzIcons.house300,
                    'ios/Runner/Assets.xcassets/tabler-home-filled.imageset/icon.svg',
                    MobileTab.home,
                  ),
                  tab(
                    'Messages',
                    BuzzIcons.messageCircle,
                    'ios/Runner/Assets.xcassets/tabler-message-circle-filled.imageset/icon.svg',
                    MobileTab.messages,
                  ),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _search(BuildContext context, [double diameter = 56]) =>
      SizedBox.square(
        dimension: diameter,
        child: IconButton(
          tooltip: 'Search',
          onPressed: () {
            unawaited(HapticFeedback.lightImpact());
            onSearch();
          },
          color: context.colors.onSurface,
          icon: const Icon(BuzzIcons.search300, size: 24),
        ),
      );
}

class _MenuNudge extends StatelessWidget {
  const _MenuNudge({
    required this.offset,
    this.axis = Axis.horizontal,
    required this.menuOpen,
    required this.alignment,
    required this.child,
  });
  final double offset;
  final Axis axis;
  final bool menuOpen;
  final Alignment alignment;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    final duration = _reduceShortcutMotion(context)
        ? Duration.zero
        : const Duration(milliseconds: 180);
    final scale = menuOpen ? .9 : 1.0;
    return IgnorePointer(
      ignoring: menuOpen,
      child: ExcludeSemantics(
        excluding: menuOpen,
        child: AnimatedContainer(
          duration: duration,
          curve: Curves.easeOutCubic,
          transformAlignment: alignment,
          transform: Matrix4.translationValues(
            axis == Axis.horizontal ? offset : 0,
            axis == Axis.vertical ? offset : 0,
            0,
          )..scaleByDouble(scale, scale, 1, 1),
          child: AnimatedOpacity(
            duration: duration,
            curve: Curves.easeOutCubic,
            opacity: menuOpen ? 0 : 1,
            child: child,
          ),
        ),
      ),
    );
  }
}

class _IosHomeTabs extends HookWidget {
  const _IosHomeTabs({required this.selected, required this.onSelect});
  final MobileTab selected;
  final ValueChanged<MobileTab> onSelect;

  @override
  Widget build(BuildContext context) {
    final bridge = useState<MethodChannel?>(null);
    final active = navigationPrimaryForeground(context).toARGB32();
    final inactive = navigationSecondaryForeground(context).toARGB32();
    final appearance = {
      'selected': selected.name,
      'active': active,
      'inactive': inactive,
    };
    final callback = useRef(onSelect)..value = onSelect;
    useEffect(() {
      final channel = bridge.value;
      if (channel == null) return null;
      channel.setMethodCallHandler((call) async {
        if (call.method == 'selected') {
          switch (call.arguments) {
            case 'home':
              callback.value(MobileTab.home);
            case 'messages':
              callback.value(MobileTab.messages);
          }
        }
      });
      return () => channel.setMethodCallHandler(null);
    }, [bridge.value]);
    useEffect(() {
      bridge.value?.invokeMethod<void>('update', appearance);
      return null;
    }, [bridge.value, selected, active, inactive]);
    return UiKitView(
      viewType: 'buzz/home_tabs',
      creationParamsCodec: const StandardMessageCodec(),
      creationParams: appearance,
      onPlatformViewCreated: (id) =>
          bridge.value = MethodChannel('buzz/home_tabs/$id'),
    );
  }
}
