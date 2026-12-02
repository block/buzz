part of '../compose_bar.dart';

// Hardware keyboards only: software Return keeps its newline. While the
// suggestion picker is shown, Tab and Enter accept its first selectable row
// (or do nothing when it has none); otherwise Enter sends and Tab traverses.
// Shift+Enter leaves newline handling to the field. An editor with no
// [send], such as the message edit sheet, keeps Enter as a newline whenever
// the picker is not shown. With [format], desktop Buzz's formatting chords
// wrap the selection in Markdown.
KeyEventResult _handleComposerHardwareKey(
  KeyEvent event,
  TextEditingController controller, {
  required bool inputOwned,
  required (String?, String?) query,
  required (String?, String?) renderedQuery,
  required bool pickerVisible,
  required VoidCallback? acceptSuggestion,
  required Future<void> Function()? send,
  void Function(String prefix, [String? suffix])? format,
}) {
  if (inputOwned) return KeyEventResult.handled;
  // A new query must render its own rows before a key can select one.
  if (query != renderedQuery) {
    pickerVisible = query != (null, null);
    acceptSuggestion = null;
  }
  if (event is KeyUpEvent || !controller.value.composing.isCollapsed) {
    return KeyEventResult.ignored;
  }
  final keyboard = HardwareKeyboard.instance;
  final key = event.logicalKey;
  final markdown = format == null ? null : _composerFormatFor(event, keyboard);
  if (markdown != null) {
    if (event is KeyDownEvent) format!(markdown.$1, markdown.$2);
    return KeyEventResult.handled;
  }
  if (key == LogicalKeyboardKey.tab &&
      !keyboard.isShiftPressed &&
      !keyboard.isControlPressed &&
      !keyboard.isAltPressed &&
      !keyboard.isMetaPressed) {
    if (!pickerVisible) return KeyEventResult.ignored;
    if (event is KeyDownEvent) acceptSuggestion?.call();
    return KeyEventResult.handled;
  }
  final isEnter =
      key == LogicalKeyboardKey.enter || key == LogicalKeyboardKey.numpadEnter;
  if (!isEnter ||
      keyboard.isShiftPressed ||
      keyboard.isControlPressed ||
      keyboard.isAltPressed ||
      keyboard.isMetaPressed) {
    return KeyEventResult.ignored;
  }
  // Android IMEs can emit Enter KeyEvents without a physical scan code.
  // Flutter gives those synthetic Android-plane keys, not USB Enter keys.
  if (defaultTargetPlatform == TargetPlatform.android &&
      event.physicalKey != PhysicalKeyboardKey.enter &&
      event.physicalKey != PhysicalKeyboardKey.numpadEnter) {
    return KeyEventResult.ignored;
  }
  if (!pickerVisible && send == null) return KeyEventResult.ignored;
  if (event is KeyDownEvent) {
    if (pickerVisible) {
      acceptSuggestion?.call();
    } else if (send != null) {
      unawaited(send());
    }
  }
  return KeyEventResult.handled;
}

/// Desktop Buzz's composer chords, with Command on iOS and Control elsewhere.
const _composerFormats = [
  (SingleActivator(LogicalKeyboardKey.keyB, meta: true), '**', '**'),
  (SingleActivator(LogicalKeyboardKey.keyI, meta: true), '_', '_'),
  (
    SingleActivator(LogicalKeyboardKey.keyX, meta: true, shift: true),
    '~~',
    '~~',
  ),
  (SingleActivator(LogicalKeyboardKey.keyE, meta: true), '`', '`'),
  // Slack's inline code chord, for people moving over.
  (SingleActivator(LogicalKeyboardKey.keyC, meta: true, shift: true), '`', '`'),
  (
    SingleActivator(LogicalKeyboardKey.keyC, meta: true, alt: true),
    '```\n',
    '\n```',
  ),
  (
    SingleActivator(
      LogicalKeyboardKey.keyC,
      meta: true,
      alt: true,
      shift: true,
    ),
    '```\n',
    '\n```',
  ),
];

(String, String)? _composerFormatFor(
  KeyEvent event,
  HardwareKeyboard keyboard,
) {
  if (event is KeyUpEvent) return null;
  for (final (activator, prefix, suffix) in _composerFormats) {
    if (modifierActivator(activator).accepts(event, keyboard)) {
      return (prefix, suffix);
    }
  }
  return null;
}
