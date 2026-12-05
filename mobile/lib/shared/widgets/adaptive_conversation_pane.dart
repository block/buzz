import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:duo_kit/duo_kit.dart';

import '../diagnostics/diagnostic_navigation_observer.dart';
import 'duo_toolbar.dart';
import 'app_route_observer.dart';
import 'bottom_up_page_route.dart';
import 'covered_route_keyboard_insets.dart';
import 'ios_navigation_metrics.dart';
import 'duo_workspace_scaffold.dart';

import '../theme/theme.dart';

/// Duo uses the phone navigation model in portrait, even on its large display.
/// Callers inside a pane supply the full window size.
bool usesConversationPanes(
  BuildContext context, {
  FoldStrip? strip,
  Size? windowSize,
}) {
  final size = windowSize ?? MediaQuery.sizeOf(context);
  final rail = strip ?? FoldGeometry.of(context).strip;
  // The portrait Duo status cluster becomes a tall top inset, not a side
  // strip. Keep that phone layout compact without excluding ordinary iPads.
  final phoneStatusCluster = MediaQuery.viewPaddingOf(context).top > 50;
  if (defaultTargetPlatform == TargetPlatform.iOS &&
      size.height >= size.width &&
      (rail != null || phoneStatusCluster || size.shortestSide < 600)) {
    return false;
  }
  final bookDivision = bookDivisionOf(context);
  // A landscape phone is wide enough for the breakpoint, but not for two
  // usable panes. Fold geometry keeps Duo eligible in its supported poses.
  if (size.shortestSide < 600 && rail == null && bookDivision == null) {
    return false;
  }
  return bookDivision != null || size.width - (rail?.width ?? 0) >= 640;
}

/// The active vertical fold, in window coordinates, when held like a book.
Rect? bookDivisionOf(BuildContext context) {
  final geometry = FoldGeometry.of(context);
  final division = geometry.division;
  if (division != null &&
      division.axis == Axis.vertical &&
      division.isHalfOpened) {
    return division.bounds;
  }
  final native = IosNavigationMetrics.of(context);
  return native.windowSize == geometry.size ? native.bookDivision : null;
}

double _splitListWidth(
  double width,
  Rect? book,
  double leftInset,
  double? preferred,
  double? fraction,
) {
  if (book != null) return book.center.dx - leftInset;
  if (fraction != null) return (width - 1) * fraction;
  return preferred?.clamp(0.0, (width - 1) / 2) ??
      (width / 3).clamp(280.0, 360.0);
}

const duoMessagesListWidth = 375.0;

/// Fades the whole window to the chat surface while the native route moves
/// the centered conversation. Back gestures drive the same animation in reverse.
///
/// The conversation gets its own navigator inside the column, so the threads,
/// sheets and pages it opens stay centered too.
class CenteredConversationRoute extends MaterialPageRoute<void> {
  CenteredConversationRoute({required super.builder});

  final _column = GlobalKey<NavigatorState>();
  final _observer = appRouteObserver.createNestedObserver();
  late final _first = _CenteredFirstPageRoute(this);

  /// The centered route whose first page [context] is in, if any.
  static CenteredConversationRoute? ofFirstPage(BuildContext context) =>
      switch (ModalRoute.of(context)) {
        _CenteredFirstPageRoute(:final column) => column,
        _ => null,
      };

  // A page pushed inside the column, or a veto from the conversation, takes
  // Back first. The swipe is disabled until the column is back at its start.
  @override
  RoutePopDisposition get popDisposition =>
      _first.navigator != null &&
          (!_first.isCurrent ||
              _first.popDisposition == RoutePopDisposition.doNotPop)
      ? RoutePopDisposition.doNotPop
      : super.popDisposition;

  @override
  void onPopInvokedWithResult(bool didPop, void result) {
    if (!didPop) _column.currentState?.maybePop();
    super.onPopInvokedWithResult(didPop, result);
  }

  // Reduce Motion paints the backdrop at once only while opening.
  var _opened = false;

  @override
  TickerFuture didPush() => super.didPush()..then((_) => _opened = true);

  @override
  Widget buildContent(BuildContext context) {
    // The column's pages are current inside it even while another route
    // covers the whole conversation.
    final current = ModalRoute.isCurrentOf(context) ?? true;
    return CenteredConversationColumn(
      // A sheet that keeps the chat's controls leaves them in the rail.
      active: current || BottomUpPageRoute.hasRetainedControls(_first),
      child: _ConversationPaneActive(
        active: current,
        child: Navigator(
          key: _column,
          observers: [_observer],
          onGenerateInitialRoutes: (_, _) => [_first],
        ),
      ),
    );
  }

  @override
  Widget buildTransitions(
    BuildContext context,
    Animation<double> animation,
    Animation<double> secondaryAnimation,
    Widget child,
  ) {
    // iOS reports Reduce Motion separately from disabled animations.
    final reduceMotion =
        MediaQuery.disableAnimationsOf(context) ||
        WidgetsBinding
            .instance
            .platformDispatcher
            .accessibilityFeatures
            .reduceMotion;
    return Stack(
      fit: StackFit.expand,
      children: [
        IgnorePointer(
          child: ListenableBuilder(
            listenable: animation,
            builder: (context, backdrop) => Opacity(
              key: const ValueKey('conversation-backdrop-fade'),
              // Closing, including a back swipe and its cancel, still follows
              // the route so Home appears as it goes.
              opacity: reduceMotion && !_opened ? 1 : animation.value,
              child: backdrop,
            ),
            child: ColoredBox(color: Theme.of(context).scaffoldBackgroundColor),
          ),
        ),
        super.buildTransitions(context, animation, secondaryAnimation, child),
      ],
    );
  }
}

/// The conversation a [CenteredConversationRoute] opens with. Back from it
/// closes the whole route, so it returns to Home rather than an empty column.
class _CenteredFirstPageRoute extends MaterialPageRoute<void> {
  _CenteredFirstPageRoute(this.column) : super(builder: column.builder);

  final CenteredConversationRoute column;

  @override
  void install() {
    super.install();
    addLocalHistoryEntry(LocalHistoryEntry(onRemove: _close));
  }

  void _close() {
    final navigator = column.navigator;
    if (column.isCurrent) {
      navigator?.pop();
    } else if (column.isActive) {
      navigator?.removeRoute(column);
    }
  }
}

/// Centers the usable Messages detail width in the open Duo window.
///
/// Every pose builds the same wrappers, so folding or rotating keeps the
/// conversation, its composer and its scroll position mounted.
class CenteredConversationColumn extends StatelessWidget {
  const CenteredConversationColumn({
    super.key,
    this.active = true,
    required this.child,
  });

  /// Whether the column's rail controls are live.
  final bool active;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    final view = View.of(context);
    final size = view.physicalSize / view.devicePixelRatio;
    final strip = FoldGeometry.of(context).strip;
    final book = bookDivisionOf(context);
    final media = MediaQuery.of(context);
    final parent = DuoToolbarScope.maybeOf(context);
    final centered =
        size.width > size.height &&
        (strip != null || book != null) &&
        usesConversationPanes(context, strip: strip, windowSize: size);
    double? width;
    if (centered) {
      final available = size.width - (strip?.width ?? 0);
      final leftInset = strip?.side == FoldStripSide.left ? strip!.width : 0.0;
      final list = _splitListWidth(
        available,
        book,
        leftInset,
        strip == null ? null : duoMessagesListWidth,
        null,
      );
      width = available - list - (book == null ? 1 : book.width / 2);
    }
    return Center(
      child: SizedBox(
        width: width ?? double.infinity,
        height: double.infinity,
        child: MediaQuery(
          data: width == null
              ? media
              : media.copyWith(
                  size: Size(width, size.height),
                  padding: media.padding.copyWith(left: 0, right: 0),
                  viewPadding: media.viewPadding.copyWith(left: 0, right: 0),
                ),
          child: DuoToolbarScope(
            strip: strip,
            active: active && (parent?.active ?? true),
            leadingSlots: width == null ? parent?.leadingSlots ?? 0 : 0,
            contentInsets: width == null
                ? duoContentInsetsOf(context)
                : EdgeInsets.zero,
            child: child,
          ),
        ),
      ),
    );
  }
}

final _compactPaneNavigators = Expando<GlobalKey<NavigatorState>>();
final _paneNavigators = Expando<GlobalKey<NavigatorState>>();

/// The sheet, dialog or page pushed onto the detail pane's own navigator over
/// the selected conversation, in any layout, or null when none is. Shortcuts
/// leave a sheet or dialog every key, and a page the keys that would replace
/// the conversation, so they can't discard an unsaved edit.
Route<dynamic>? conversationPaneDetailCover(Route<dynamic> route) {
  final navigator = _paneNavigators[route]?.currentState;
  if (navigator == null) return null;
  Route<dynamic>? top;
  // A predicate that accepts the first route it sees pops nothing.
  navigator.popUntil((nested) {
    top = nested;
    return true;
  });
  return top?.settings is Page ? null : top;
}

/// Unwinds a compact destination or a centered conversation for a shortcut,
/// without bypassing page vetoes. Returns false for other routes or when a
/// nested page refuses to close.
bool popCompactConversationDestination(Route<dynamic> route) {
  final navigator = switch (route) {
    CenteredConversationRoute(:final _column) => _column,
    _ => _compactPaneNavigators[route],
  }?.currentState;
  if (navigator == null) return false;
  var cleared = false;
  navigator.popUntil((nested) {
    if (nested.popDisposition == RoutePopDisposition.doNotPop) return true;
    cleared = nested.isFirst;
    return cleared;
  });
  return cleared;
}

/// Selection belongs to the workspace, rather than to a particular display pose.
class ConversationPaneController extends ChangeNotifier {
  final _nativeHeaderKey = GlobalKey();

  /// Reveals the pane for explicit navigation, including an already selected chat.
  VoidCallback? onOpen;
  String? selectedId;
  WidgetBuilder? detailBuilder;
  bool animateSelection = true;
  int _request = 0;
  // Deep-link requests may target the same item after its nested route popped.
  // A fresh page identity reruns initialization without clearing the selection
  // when Navigator removes the previous page.
  LocalKey get selectionKey => ValueKey((selectedId, _request));

  void open(
    String id,
    WidgetBuilder builder, {
    bool animate = true,
    bool reopen = false,
  }) {
    onOpen?.call();
    if (id == selectedId && !reopen) return;
    if (reopen) _request++;
    selectedId = id;
    detailBuilder = builder;
    animateSelection = animate;
    notifyListeners();
  }

  void clear() {
    if (selectedId == null) return;
    selectedId = null;
    detailBuilder = null;
    notifyListeners();
  }
}

class ConversationPaneScope
    extends InheritedNotifier<ConversationPaneController> {
  ConversationPaneScope({
    required ConversationPaneController controller,
    required Widget child,
    bool active = true,
    super.key,
  }) : super(
         notifier: controller,
         child: _ConversationPaneActive(active: active, child: child),
       );

  /// Only the selected page owns the pane's implicit root navigation.
  /// Imperatively pushed pages retain ordinary Back navigation.
  static bool isBaseRouteOf(BuildContext context) {
    final controller = maybeOf(context);
    final settings = ModalRoute.of(context)?.settings;
    return controller?.selectedId != null &&
        settings is Page &&
        settings.key == controller!.selectionKey;
  }

  /// Keeps the native header surface alive across immediate sidebar selections.
  /// Conversation state still belongs to its separately keyed route.
  static GlobalKey? nativeHeaderKeyOf(BuildContext context) {
    final controller = maybeOf(context);
    if (!isBaseRouteOf(context) || !_isWide(context)) return null;
    return controller?._nativeHeaderKey;
  }

  /// A replaced zero-duration page can remain mounted until frame cleanup.
  /// It must relinquish the shared header before the next page adopts it.
  static bool isReplacedBaseRouteOf(BuildContext context) {
    final settings = ModalRoute.of(context)?.settings;
    return settings is _ConversationDetailPage &&
        !isBaseRouteOf(context) &&
        _isWide(context);
  }

  static bool _isWide(BuildContext context) => usesConversationPanes(
    context,
    windowSize:
        View.of(context).physicalSize / View.of(context).devicePixelRatio,
  );

  /// Depends only on [active], which flips whenever a route covers the pane,
  /// so readers of [maybeOf] (rows, the list) don't rebuild with it.
  static bool isActiveOf(BuildContext context) =>
      context
          .dependOnInheritedWidgetOfExactType<_ConversationPaneActive>()
          ?.active ??
      true;

  /// [isActiveOf] read once, for callers outside build.
  static bool readActive(BuildContext context) =>
      context
          .getInheritedWidgetOfExactType<_ConversationPaneActive>()
          ?.active ??
      true;

  static ConversationPaneController? maybeOf(BuildContext context) => context
      .dependOnInheritedWidgetOfExactType<ConversationPaneScope>()
      ?.notifier;
}

class _ConversationPaneActive extends InheritedWidget {
  const _ConversationPaneActive({required this.active, required super.child});

  final bool active;

  @override
  bool updateShouldNotify(_ConversationPaneActive oldWidget) =>
      active != oldWidget.active;
}

/// Keeps both the list and its detail navigator mounted across compact/regular
/// layouts, so opening or closing Duo does not recreate the composer or thread.
class AdaptiveConversationPane extends HookConsumerWidget {
  const AdaptiveConversationPane({
    required this.controller,
    required this.list,
    this.active = true,
    this.strip,
    this.emptyLabel = 'Select a conversation',
    this.emptyContent,
    this.listWidthFraction,
    this.preferredListWidth,
    this.persistentSelection = false,
    this.requireFoldForSplit = false,
    this.expandList = false,
    this.listToolbarSlots = 0,
    this.pauseCoveredList = true,
    super.key,
  });

  final bool persistentSelection;
  final bool requireFoldForSplit;
  final bool expandList;

  /// Rail slots reserved for workspace controls that stay active in wide mode.
  final int listToolbarSlots;

  /// Whether a covered list pauses as a whole. When false, the list pauses
  /// its own slots with [PauseWhenCovered].
  final bool pauseCoveredList;

  /// Optional list share of the usable width; defaults to the compact sidebar.
  final double? listWidthFraction;

  /// Preferred sidebar width, capped at half the usable area for narrow windows.
  final double? preferredListWidth;
  final String emptyLabel;
  final Widget? emptyContent;
  final FoldStrip? strip;
  final ConversationPaneController controller;
  final Widget list;
  final bool active;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final routeObserver = useMemoized(appRouteObserver.createNestedObserver);
    final screenObserver = useMemoized(
      ref.read(diagnosticScreenTrailProvider).observer,
    );
    useEffect(() => screenObserver.dispose, [screenObserver]);
    final navigator = useMemoized(() => GlobalKey<NavigatorState>());
    final ownerRoute = ModalRoute.of(context);
    useEffect(() {
      return () {
        if (ownerRoute != null &&
            _compactPaneNavigators[ownerRoute] == navigator) {
          _compactPaneNavigators[ownerRoute] = null;
        }
        if (ownerRoute != null && _paneNavigators[ownerRoute] == navigator) {
          _paneNavigators[ownerRoute] = null;
        }
      };
    }, [ownerRoute, navigator]);
    // The compact detail route that fully covers the list. While a detail
    // pushes, pops or follows a back swipe, the list stays painted beneath it.
    final coveringDetail = useValueNotifier<Route<Object?>?>(null);
    // Compact detail routes still mounted. A pop clears the selection as it
    // starts, so the detail stays onstage until its reverse transition ends.
    // Not disposed with the pane: a detail unmounting with the pane reports
    // after the frame, once the pane is gone.
    final mountedDetails = useMemoized(() => ValueNotifier(0));
    return ConversationPaneScope(
      controller: controller,
      active: active && (ModalRoute.isCurrentOf(context) ?? true),
      child: ListenableBuilder(
        listenable: controller,
        builder: (context, _) => LayoutBuilder(
          builder: (context, constraints) {
            final stripWidth = strip?.width ?? 0;
            final leftInset = strip?.side == FoldStripSide.left
                ? stripWidth
                : 0.0;
            final rightInset = strip?.side == FoldStripSide.right
                ? stripWidth
                : 0.0;
            final contentWidth = constraints.maxWidth - stripWidth;
            final wide =
                (!requireFoldForSplit || strip != null) &&
                usesConversationPanes(context, strip: strip);
            final book = wide ? bookDivisionOf(context) : null;
            final selected = controller.selectedId;
            final detailActive = active && !expandList;
            final detailShown =
                detailActive && (ModalRoute.isCurrentOf(context) ?? true);
            if (ownerRoute != null) {
              _compactPaneNavigators[ownerRoute] =
                  detailActive && !wide && selected != null ? navigator : null;
              _paneNavigators[ownerRoute] = detailActive ? navigator : null;
            }
            // Pane surfaces meet at the fold so their header backdrops remain
            // continuous. Content insets below keep controls out of its bounds.
            final listWidth = wide
                ? _splitListWidth(
                    contentWidth,
                    book,
                    leftInset,
                    preferredListWidth,
                    listWidthFraction,
                  )
                : constraints.maxWidth;
            final detailLeft =
                book?.center.dx ?? (wide ? listWidth + leftInset + 1 : 0.0);
            return TweenAnimationBuilder<Offset>(
              tween: Tween(end: Offset(listWidth, detailLeft)),
              duration: wide && !MediaQuery.disableAnimationsOf(context)
                  ? const Duration(milliseconds: 240)
                  : Duration.zero,
              curve: Curves.easeInOutCubic,
              builder: (context, geometry, _) {
                final listWidth = geometry.dx;
                final detailLeft = geometry.dy;
                final detailWidth = constraints.maxWidth - detailLeft;
                return Stack(
                  fit: StackFit.expand,
                  children: [
                    Positioned(
                      left: 0,
                      top: 0,
                      bottom: 0,
                      width: expandList
                          ? constraints.maxWidth
                          : wide
                          ? listWidth + leftInset
                          : listWidth,
                      child: ValueListenableBuilder(
                        valueListenable: coveringDetail,
                        builder: (context, covering, list) => Offstage(
                          offstage:
                              !expandList &&
                              !wide &&
                              selected != null &&
                              (covering?.isActive ?? false),
                          child: list,
                        ),
                        child: _CoveredList(
                          covered: !expandList && !wide && selected != null,
                          pause: pauseCoveredList,
                          child: MediaQueryOverride(
                            transform: (media) => media.copyWith(
                              size: Size(
                                expandList ? constraints.maxWidth : listWidth,
                                constraints.maxHeight,
                              ),
                            ),
                            child: DuoToolbarScope(
                              strip: strip,
                              contentInsets: EdgeInsets.only(
                                left: leftInset,
                                right: wide && !expandList
                                    ? (book?.width ?? 0) / 2
                                    : rightInset,
                              ),
                              active:
                                  active &&
                                  (expandList ||
                                      selected == null ||
                                      (wide &&
                                          (persistentSelection ||
                                              listToolbarSlots > 0))) &&
                                  (ModalRoute.isCurrentOf(context) ?? true),
                              child: list,
                            ),
                          ),
                        ),
                      ),
                    ),
                    Positioned(
                      left: detailLeft,
                      top: 0,
                      bottom: 0,
                      width: detailWidth,
                      child: ValueListenableBuilder<int>(
                        valueListenable: mountedDetails,
                        builder: (context, mounted, detail) {
                          final shown =
                              !expandList &&
                              (wide || selected != null || mounted > 0);
                          return Offstage(
                            offstage: !shown,
                            child: TickerMode(enabled: shown, child: detail!),
                          );
                        },
                        child: MediaQueryOverride(
                          transform: (media) => media.copyWith(
                            size: Size(detailWidth, constraints.maxHeight),
                          ),
                          // A conversation hidden behind Home must not read
                          // what arrives while the user is elsewhere.
                          child: _ConversationPaneActive(
                            active: detailShown,
                            child: DuoToolbarScope(
                              strip: strip,
                              leadingSlots: wide ? listToolbarSlots : 0,
                              contentInsets: EdgeInsets.only(
                                left: wide ? (book?.width ?? 0) / 2 : leftInset,
                                right: rightInset,
                              ),
                              active: detailShown && selected != null,
                              child: Semantics(
                                container: true,
                                explicitChildNodes: true,
                                child: PopScope<Object?>(
                                  canPop:
                                      !detailActive ||
                                      selected == null ||
                                      (wide && persistentSelection),
                                  onPopInvokedWithResult: (didPop, result) {
                                    if (!didPop &&
                                        detailActive &&
                                        selected != null &&
                                        !(wide && persistentSelection)) {
                                      navigator.currentState!.maybePop(result);
                                    }
                                  },
                                  child: ExcludeFocus(
                                    excluding: expandList || selected == null,
                                    child: NavigatorPopHandler<Object?>(
                                      enabled:
                                          detailActive &&
                                          wide &&
                                          persistentSelection,
                                      onPopWithResult: (result) =>
                                          navigator.currentState!.pop(result),
                                      child: Navigator(
                                        requestFocus:
                                            !expandList && selected != null,
                                        key: navigator,
                                        observers: [
                                          routeObserver,
                                          screenObserver,
                                        ],
                                        pages: [
                                          if (!(wide &&
                                              persistentSelection &&
                                              selected != null))
                                            MaterialPage<void>(
                                              key: const ValueKey(
                                                'conversation-placeholder',
                                              ),
                                              // Compact panes show the list
                                              // through this page while a
                                              // detail pushes or pops.
                                              child: !wide
                                                  ? const SizedBox.shrink()
                                                  : Material(
                                                      color: context
                                                          .colors
                                                          .surface,
                                                      child: Center(
                                                        child:
                                                            emptyContent ??
                                                            Text(
                                                              emptyLabel,
                                                              textAlign:
                                                                  TextAlign
                                                                      .center,
                                                              style: Theme.of(context)
                                                                  .textTheme
                                                                  .bodyLarge
                                                                  ?.copyWith(
                                                                    color: Theme.of(
                                                                      context,
                                                                    ).colorScheme.onSurfaceVariant,
                                                                    decoration:
                                                                        TextDecoration
                                                                            .none,
                                                                  ),
                                                            ),
                                                      ),
                                                    ),
                                            ),
                                          if (selected != null)
                                            _ConversationDetailPage(
                                              key: controller.selectionKey,
                                              animate:
                                                  !wide &&
                                                  controller.animateSelection,
                                              child: _CoveringDetail(
                                                covering: coveringDetail,
                                                mounted: mountedDetails,
                                                builder:
                                                    controller.detailBuilder!,
                                              ),
                                            ),
                                        ],
                                        onDidRemovePage: (page) {
                                          if (page.key ==
                                              controller.selectionKey) {
                                            controller.clear();
                                          }
                                        },
                                      ),
                                    ),
                                  ),
                                ),
                              ),
                            ),
                          ),
                        ),
                      ),
                    ),
                    if (wide && !expandList)
                      Positioned(
                        left: listWidth + leftInset,
                        top: 0,
                        bottom: 0,
                        width: 1,
                        child: IgnorePointer(
                          child: ColoredBox(
                            color: context.colors.outlineVariant,
                          ),
                        ),
                      ),
                  ],
                );
              },
            );
          },
        ),
      ),
    );
  }
}

/// Hides the compact list from input, focus and screen readers while a
/// detail sits above it, even during a transition that still paints it.
class _CoveredList extends StatelessWidget {
  const _CoveredList({
    required this.covered,
    required this.pause,
    required this.child,
  });

  final bool covered;
  final bool pause;
  final Widget child;

  @override
  Widget build(BuildContext context) => TickerMode(
    enabled: !(pause && covered),
    child: _ListCovered(
      covered: covered,
      child: IgnorePointer(
        ignoring: covered,
        child: ExcludeFocus(
          excluding: covered,
          child: ExcludeSemantics(
            excluding: covered,
            // A detail's keyboard must not relayout the list it covers. The
            // scope keeps the detail's focus from counting as the list's own.
            child: FocusScope(
              child: CoveredRouteKeyboardInsets(
                isCovered: covered,
                child: child,
              ),
            ),
          ),
        ),
      ),
    ),
  );
}

/// Pauses [child] while a detail covers the compact list, when [enabled].
///
/// A ticker mode flip rebuilds every consumer below it, so a slot nobody can
/// see passes false to keep its mode steady through covers.
class PauseWhenCovered extends StatelessWidget {
  const PauseWhenCovered({
    required this.enabled,
    required this.child,
    super.key,
  });

  final bool enabled;
  final Widget child;

  @override
  Widget build(BuildContext context) => TickerMode(
    enabled:
        !enabled ||
        context.dependOnInheritedWidgetOfExactType<_ListCovered>()?.covered !=
            true,
    child: child,
  );
}

class _ListCovered extends InheritedWidget {
  const _ListCovered({required this.covered, required super.child});

  final bool covered;

  @override
  bool updateShouldNotify(_ListCovered oldWidget) =>
      oldWidget.covered != covered;
}

/// Derives [child]'s [MediaQuery] in a leaf, so the caller's build does not
/// depend on every field (keyboard insets change on each animation frame).
class MediaQueryOverride extends StatelessWidget {
  const MediaQueryOverride({
    required this.transform,
    required this.child,
    super.key,
  });

  final MediaQueryData Function(MediaQueryData) transform;
  final Widget child;

  @override
  Widget build(BuildContext context) =>
      MediaQuery(data: transform(MediaQuery.of(context)), child: child);
}

/// Reports its route as [covering] once the route fully covers the compact
/// list, and withdraws it while the route pushes, pops or follows a back swipe.
class _CoveringDetail extends HookWidget {
  const _CoveringDetail({
    required this.covering,
    required this.mounted,
    required this.builder,
  });

  final ValueNotifier<Route<Object?>?> covering;

  /// Counts mounted details. A popped route unmounts its content only once
  /// its reverse transition has finished.
  final ValueNotifier<int> mounted;
  final WidgetBuilder builder;

  @override
  Widget build(BuildContext context) {
    final route = ModalRoute.of(context);
    final navigator = Navigator.of(context);
    useEffect(() {
      // The count rebuilds an ancestor, which cannot rebuild while this
      // mounts or unmounts.
      WidgetsBinding.instance.addPostFrameCallback((_) => mounted.value++);
      return () =>
          WidgetsBinding.instance.addPostFrameCallback((_) => mounted.value--);
    }, [mounted]);
    useEffect(() {
      if (route == null) return null;
      void sync() {
        final settled =
            route.animation?.status != AnimationStatus.forward &&
            route.animation?.status != AnimationStatus.reverse &&
            !navigator.userGestureInProgress;
        if (settled && route.isCurrent) {
          covering.value = route;
        } else if (covering.value == route) {
          covering.value = null;
        }
      }

      void syncStatus(AnimationStatus _) => sync();
      route.animation?.addStatusListener(syncStatus);
      navigator.userGestureInProgressNotifier.addListener(sync);
      // An immediate route can settle before these listeners attach.
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (context.mounted) sync();
      });
      return () {
        route.animation?.removeStatusListener(syncStatus);
        navigator.userGestureInProgressNotifier.removeListener(sync);
      };
    }, [route, navigator]);
    return builder(context);
  }
}

/// Keeps the route identity stable across layout changes. Sidebar selections
/// are immediate; compact navigation retains the platform push and back swipe.
class _ConversationDetailPage extends MaterialPage<void> {
  const _ConversationDetailPage({
    required this.animate,
    required super.child,
    super.key,
  });

  final bool animate;

  @override
  Route<void> createRoute(BuildContext context) =>
      _ConversationDetailRoute(this);
}

class _ConversationDetailRoute extends MaterialPageRoute<void> {
  _ConversationDetailRoute(_ConversationDetailPage page)
    : super(builder: (_) => page.child, settings: page);

  _ConversationDetailPage get _page => settings as _ConversationDetailPage;

  @override
  Widget buildContent(BuildContext context) => _page.child;

  @override
  Duration get transitionDuration =>
      _page.animate ? super.transitionDuration : Duration.zero;

  @override
  Duration get reverseTransitionDuration =>
      _page.animate ? super.reverseTransitionDuration : Duration.zero;

  @override
  Widget buildTransitions(
    BuildContext context,
    Animation<double> animation,
    Animation<double> secondaryAnimation,
    Widget child,
  ) => super.buildTransitions(
    context,
    _page.animate ? animation : kAlwaysCompleteAnimation,
    secondaryAnimation,
    child,
  );
}

/// Opens a result in its workspace's detail pane, or an ordinary pushed route.
Future<void> openConversationPane(
  BuildContext context,
  String selectionId,
  WidgetBuilder builder, {
  bool reopen = false,
}) async {
  final pane = ConversationPaneScope.maybeOf(context);
  if (pane != null) {
    pane.open(selectionId, builder, reopen: reopen);
  } else {
    await Navigator.of(context).push(MaterialPageRoute<void>(builder: builder));
  }
}

/// A list/detail workspace for destinations such as Search and Inbox.
class AdaptiveConversationDestination extends HookConsumerWidget {
  const AdaptiveConversationDestination({
    required this.child,
    this.emptyLabel = 'Select a conversation',
    this.listWidthFraction,
    this.controller,
    this.persistentSelection = false,
    this.requireFoldForSplit = false,
    this.listToolbarSlots = 0,
    this.preferredListWidth,
    super.key,
  });

  /// Optional list share of the usable width; defaults to the compact sidebar.
  final ConversationPaneController? controller;
  final bool persistentSelection;
  final bool requireFoldForSplit;

  /// Rail slots reserved for workspace controls that stay active in wide mode.
  final int listToolbarSlots;

  /// Preferred sidebar width, capped to preserve room for its detail pane.
  final double? preferredListWidth;
  final double? listWidthFraction;
  final String emptyLabel;
  final Widget child;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final ownedController = useMemoized(ConversationPaneController.new);
    useEffect(() => ownedController.dispose, [ownedController]);
    final controller = this.controller ?? ownedController;
    final strip = FoldGeometry.of(context).strip;
    return ColoredBox(
      color: context.colors.surface,
      child: DuoWorkspaceScaffold(
        navigationBuilder: (_, _) => const SizedBox.shrink(),
        body: MediaQueryOverride(
          transform: (media) => media.removePadding(
            removeLeft: strip?.side == FoldStripSide.left,
            removeRight: strip?.side == FoldStripSide.right,
          ),
          child: AdaptiveConversationPane(
            active: DuoToolbarScope.maybeOf(context)?.active ?? true,
            controller: controller,
            persistentSelection: persistentSelection,
            requireFoldForSplit: requireFoldForSplit,
            listToolbarSlots: listToolbarSlots,
            emptyLabel: emptyLabel,
            listWidthFraction: listWidthFraction,
            preferredListWidth: preferredListWidth,
            strip: strip,
            list: child,
          ),
        ),
      ),
    );
  }
}
