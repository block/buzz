import 'dart:async';

import '../../shared/widgets/navigation_button_surface.dart';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:flutter_svg/flutter_svg.dart';

import '../../shared/theme/theme.dart';
import '../../shared/theme/buzz_icons.dart';

bool _reduceShortcutMotion(BuildContext context) =>
    MediaQuery.disableAnimationsOf(context) ||
    (defaultTargetPlatform == TargetPlatform.iOS &&
        View.of(context).platformDispatcher.accessibilityFeatures.reduceMotion);

enum MobileTab { messages, home }

const _nativeTabWidth = 192.0;
// UIKit insets the glass capsule by 20 points on each side.
const _navigationWidth = _nativeTabWidth - 40;

/// Home and Messages tabs for the bottom bar or Duo rail.
class MessagesNavigationBar extends StatelessWidget {
  const MessagesNavigationBar({
    super.key,
    required this.selectedTab,
    required this.selectTab,
    this.axis = Axis.horizontal,
  });
  final MobileTab selectedTab;
  final ValueChanged<MobileTab> selectTab;
  final Axis axis;

  @override
  Widget build(BuildContext context) {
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

    if (axis == Axis.vertical) {
      return SizedBox(
        width: 50,
        height: 118,
        child: _IosHomeTabs(
          selected: selectedTab,
          onSelect: selectTab,
          vertical: true,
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
                      : const Duration(milliseconds: 280),
                  curve: Curves.easeInOut,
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
}

class _IosHomeTabs extends HookWidget {
  const _IosHomeTabs({
    required this.selected,
    required this.onSelect,
    this.vertical = false,
  });
  final bool vertical;
  final MobileTab selected;
  final ValueChanged<MobileTab> onSelect;

  @override
  Widget build(BuildContext context) {
    final bridge = useState<MethodChannel?>(null);
    final active = navigationPrimaryForeground(context).toARGB32();
    final inactive = navigationSecondaryForeground(context).toARGB32();
    final appearance = {
      'selected': selected.name,
      'vertical': vertical,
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
