part of '../channel_detail_page.dart';

/// Older pages fetched without user input, while every loaded event is a
/// hidden membership notice or the loaded rows fit the viewport. Past this,
/// the list offers a button instead.
const _maxAutoOlderPages = 5;

/// A loaded page can hold only hidden self-joins and leaves, leaving no row to
/// scroll for older history. While nothing renders ([noRows]) but hidden
/// notices are [loaded] and older history remains, pages older history
/// automatically, at most [_maxAutoOlderPages] times. Returns what to show in
/// place of the empty list: a loading indicator, or a button that resumes
/// paging after the cap or a failed fetch. Null otherwise.
Widget? _useHiddenHistoryPaging({
  required BuildContext context,
  required bool noRows,
  required bool relayHistoryReady,
  required List<TimelineMessage> loaded,
  required ChannelMessagesNotifier notifier,
  required ValueNotifier<bool> isLoadingOlder,
  required ObjectRef<bool> olderFetchPaused,
}) {
  final active =
      relayHistoryReady &&
      noRows &&
      !notifier.reachedOldest &&
      loaded.any(isHiddenMembershipNotice);
  final autoPages = useRef(0);
  final resume = useState(0);
  if (!active) autoPages.value = 0;
  final capped = autoPages.value >= _maxAutoOlderPages;
  useEffect(() {
    if (!active || capped || isLoadingOlder.value || olderFetchPaused.value) {
      return null;
    }
    var cancelled = false;
    // After this build: fetching updates providers and this widget's state.
    unawaited(
      Future<void>(() {
        if (cancelled || !context.mounted) return;
        autoPages.value++;
        _fetchOlderPage(context, notifier, isLoadingOlder, olderFetchPaused);
      }),
    );
    return () => cancelled = true;
  }, [active, loaded.length, isLoadingOlder.value, resume.value]);

  if (!active) return null;
  if (isLoadingOlder.value || (!capped && !olderFetchPaused.value)) {
    return const Center(
      child: BuzzLoadingIndicator(
        size: 24,
        semanticLabel: 'Loading older messages',
      ),
    );
  }
  return _LoadEarlierButton(
    onPressed: () {
      autoPages.value = 0;
      olderFetchPaused.value = false;
      resume.value++;
    },
  );
}

/// Keeps the [hiddenHistory] spinner or button above [child], so another
/// empty-state widget doesn't hide the way to older history.
Widget _aboveHiddenHistory(Widget? hiddenHistory, Widget child) =>
    hiddenHistory == null
    ? child
    : Column(mainAxisSize: MainAxisSize.min, children: [hiddenHistory, child]);

/// Resumes paging older history when automatic paging stopped.
class _LoadEarlierButton extends StatelessWidget {
  const _LoadEarlierButton({required this.onPressed});

  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) => Center(
    child: TextButton(
      onPressed: onPressed,
      child: const Text('Load earlier messages'),
    ),
  );
}

/// Whether the oldest loaded row is wholly on screen, leaving nothing to
/// scroll toward older history. A deep-link target above unloaded history
/// can be held on screen while newer rows run below it; older pages land
/// below it, so the rows only fit when the newest row is on screen too.
bool _historyFits(
  Iterable<ItemPosition> positions,
  List<List<MainTimelineEntry>> rows,
  ChannelMessagesNotifier notifier,
) =>
    // A reconnect's re-read refuses older pages until it lands.
    !notifier.isCatchingUp &&
    positions.any(
      (position) =>
          position.index == rows.length - 1 && position.itemTrailingEdge <= 1,
    ) &&
    (!notifier.isDetachedTarget(rows.first.first.message.id) ||
        positions.any((position) => position.index == 0));

/// The oldest row when it is a detached deep-link target on screen, which an
/// older page would push out of view.
({String id, int index})? _heldTarget(
  Iterable<ItemPosition> positions,
  List<List<MainTimelineEntry>> rows,
  ChannelMessagesNotifier notifier,
) {
  if (rows.isEmpty) return null;
  final id = rows.first.first.message.id;
  final index = rows.length - 1;
  return notifier.isDetachedTarget(id) &&
          positions.any((position) => position.index == index)
      ? (id: id, index: index)
      : null;
}

/// Holds a detached target that a page is loading below, and puts it back
/// where the reader has it once the page lands: the list keeps its numeric
/// position, which now holds a newer row.
ObjectRef<({String id, int index})?> _useHeldTarget(
  BuildContext context,
  int? Function(String? id) indexOf,
  ItemPositionsListener itemPositionsListener,
  ItemScrollController itemScrollController,
) {
  final heldTarget = useRef<({String id, int index})?>(null);
  final heldIndex = indexOf(heldTarget.value?.id);
  useEffect(() {
    final held = heldTarget.value;
    // The loading row alone rebuilds without moving the target.
    if (held == null || heldIndex == null || heldIndex == held.index) {
      return null;
    }
    // A live post moves it too; keep holding until the page lands.
    heldTarget.value = (id: held.id, index: heldIndex);
    // Positions still describe the last layout, so this is where the reader
    // has the target now, after any drag while the page loaded.
    final edge = itemPositionsListener.itemPositions.value
        .where((position) => position.index == held.index)
        .firstOrNull
        ?.itemLeadingEdge;
    if (edge == null) return null;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!context.mounted || !itemScrollController.isAttached) return;
      itemScrollController.jumpTo(index: heldIndex, alignment: edge);
    });
    return null;
  }, [heldIndex]);
  return heldTarget;
}

/// History that fits the viewport can't be scrolled (Android clamping), so
/// while the loaded rows [fits] the viewport and the user hasn't [scrolled],
/// older pages are fetched automatically ([fills]). Every automatic fetch
/// since the last scroll gesture counts toward [_maxAutoOlderPages]; at the
/// cap, or after a [paused] failure, the list offers a button.
({bool fills, bool offerLoadEarlier}) _viewportFill({
  required bool fits,
  required bool scrolled,
  required bool busy,
  required int pages,
  required bool reachedOldest,
  required bool paused,
}) {
  final fills = !scrolled && !busy && fits && pages < _maxAutoOlderPages;
  return (
    fills: fills,
    offerLoadEarlier:
        fits &&
        !reachedOldest &&
        !busy &&
        (paused || pages >= _maxAutoOlderPages),
  );
}

/// Fetches one older page. A failed or thrown fetch is recorded as a pause,
/// which an explicit request or a scroll clears.
void _fetchOlderPage(
  BuildContext context,
  ChannelMessagesNotifier notifier,
  ValueNotifier<bool> isLoadingOlder,
  ObjectRef<bool> olderFetchPaused, {
  VoidCallback? onDone,
}) {
  olderFetchPaused.value = false;
  isLoadingOlder.value = true;
  notifier
      .fetchOlder()
      .then(
        (loaded) => olderFetchPaused.value = !loaded && !notifier.reachedOldest,
        onError: (Object _) => olderFetchPaused.value = true,
      )
      .whenComplete(() {
        if (!context.mounted) return;
        isLoadingOlder.value = false;
        onDone?.call();
      });
}
