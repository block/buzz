import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hooks/flutter_hooks.dart';

import '../theme/theme.dart';
import '../widgets/modal_presentation.dart';

/// Whether desktop Buzz's Mod key is Command here, as on a Mac or an iPad.
/// Elsewhere it is Control.
bool get commandIsShortcutModifier => switch (defaultTargetPlatform) {
  TargetPlatform.iOS || TargetPlatform.macOS => true,
  _ => false,
};

/// [activator] with `meta` read as Mod: Command on Apple platforms, Control
/// elsewhere, so one table serves iPads and Android tablets.
SingleActivator modifierActivator(SingleActivator activator) =>
    !activator.meta || commandIsShortcutModifier
    ? activator
    : SingleActivator(
        activator.trigger,
        control: true,
        alt: activator.alt,
        shift: activator.shift,
        includeRepeats: activator.includeRepeats,
      );

/// Hardware keyboard shortcuts for the app's workspace.
///
/// Each keeps desktop Buzz's default binding for the same action, so the keys
/// people learn on one client work on the other. None repeats while its keys
/// are held, as on desktop: a held Option+Down opens one conversation.
enum AppShortcut {
  search('Search', [
    SingleActivator(LogicalKeyboardKey.keyK, meta: true, includeRepeats: false),
    SingleActivator(LogicalKeyboardKey.keyT, meta: true, includeRepeats: false),
  ]),
  newChat('New chat', [
    SingleActivator(LogicalKeyboardKey.keyN, meta: true, includeRepeats: false),
  ]),
  activity('Open Activity', [
    SingleActivator(
      LogicalKeyboardKey.keyA,
      meta: true,
      shift: true,
      includeRepeats: false,
    ),
  ]),
  settings('Open Settings', [
    SingleActivator(
      LogicalKeyboardKey.comma,
      meta: true,
      includeRepeats: false,
    ),
  ]),
  focusComposer('Focus message box', [
    SingleActivator(LogicalKeyboardKey.keyL, meta: true, includeRepeats: false),
  ]),
  back('Go back', [
    SingleActivator(
      LogicalKeyboardKey.bracketLeft,
      meta: true,
      includeRepeats: false,
    ),
  ]),
  previousConversation('Previous conversation', [
    SingleActivator(
      LogicalKeyboardKey.arrowUp,
      alt: true,
      includeRepeats: false,
    ),
  ]),
  nextConversation('Next conversation', [
    SingleActivator(
      LogicalKeyboardKey.arrowDown,
      alt: true,
      includeRepeats: false,
    ),
  ]),
  previousUnreadConversation('Previous unread conversation', [
    SingleActivator(
      LogicalKeyboardKey.arrowUp,
      alt: true,
      shift: true,
      includeRepeats: false,
    ),
  ]),
  nextUnreadConversation('Next unread conversation', [
    SingleActivator(
      LogicalKeyboardKey.arrowDown,
      alt: true,
      shift: true,
      includeRepeats: false,
    ),
  ]),
  previousCommunity('Switch to previous community', [
    SingleActivator(
      LogicalKeyboardKey.bracketLeft,
      meta: true,
      shift: true,
      includeRepeats: false,
    ),
    SingleActivator(
      LogicalKeyboardKey.braceLeft,
      meta: true,
      shift: true,
      includeRepeats: false,
    ),
  ]),
  nextCommunity('Switch to next community', [
    SingleActivator(
      LogicalKeyboardKey.bracketRight,
      meta: true,
      shift: true,
      includeRepeats: false,
    ),
    SingleActivator(
      LogicalKeyboardKey.braceRight,
      meta: true,
      shift: true,
      includeRepeats: false,
    ),
  ]),
  help('Show keyboard shortcuts', [
    SingleActivator(
      LogicalKeyboardKey.slash,
      meta: true,
      includeRepeats: false,
    ),
  ]);

  const AppShortcut(this.title, this.bindings);

  final String title;
  final List<SingleActivator> bindings;

  bool accepts(KeyEvent event, HardwareKeyboard keyboard) => bindings.any(
    (binding) => modifierActivator(binding).accepts(event, keyboard),
  );
}

/// Mod+1 through Mod+9: the community at that place in the switcher.
const communityShortcutKeys = [
  LogicalKeyboardKey.digit1,
  LogicalKeyboardKey.digit2,
  LogicalKeyboardKey.digit3,
  LogicalKeyboardKey.digit4,
  LogicalKeyboardKey.digit5,
  LogicalKeyboardKey.digit6,
  LogicalKeyboardKey.digit7,
  LogicalKeyboardKey.digit8,
  LogicalKeyboardKey.digit9,
];

/// The community index Mod+[digit] selects, or null for any other key.
int? communityShortcutIndex(KeyEvent event, HardwareKeyboard keyboard) {
  for (final (index, key) in communityShortcutKeys.indexed) {
    if (modifierActivator(
      SingleActivator(key, meta: true, includeRepeats: false),
    ).accepts(event, keyboard)) {
      return index;
    }
  }
  return null;
}

/// Steps to the next or previous conversation a list shows. Returns whether
/// it opened one.
typedef ConversationStep =
    bool Function({required bool forward, required bool unreadOnly});

/// Where a conversation list leaves its [ConversationStep] for the keyboard.
/// The list fills it as it builds, so a key always steps through the rows it
/// last showed, and clears it when it goes away.
class ConversationStepperSlot {
  ConversationStep? step;
}

class _ShortcutComposer {
  _ShortcutComposer(this.context, this.focus);
  final BuildContext context;
  final VoidCallback focus;
}

final _composers = <_ShortcutComposer>[];

/// Lets Mod+L focus the composer at [context]. Call the result to unregister.
VoidCallback registerShortcutComposer(
  BuildContext context,
  VoidCallback focus,
) {
  final entry = _ShortcutComposer(context, focus);
  _composers.add(entry);
  return () => _composers.remove(entry);
}

/// Whether [editable] is a text field other than a composer, such as the
/// message edit sheet's, which keeps Option+Arrow for its caret.
bool _inFieldOutsideComposer(EditableTextState editable) {
  final composers = {
    for (final entry in _composers)
      if (entry.context.mounted) entry.context,
  };
  if (composers.isEmpty) return true;
  var inComposer = false;
  editable.context.visitAncestorElements((ancestor) {
    inComposer = composers.contains(ancestor);
    return !inComposer;
  });
  return !inComposer;
}

/// Focuses the newest composer whose route is showing; null when none is.
VoidCallback? shortcutComposerFocus() {
  for (final entry in _composers.reversed) {
    if (!entry.context.mounted) continue;
    if (!(ModalRoute.of(entry.context)?.isCurrent ?? true)) continue;
    return entry.focus;
  }
  return null;
}

/// The action an [AppShortcut] runs now, or null when it has none here. The
/// action returns whether it did anything; when it didn't, or there is no
/// action, the key goes on to the focused widget.
typedef AppShortcutAction = bool Function()? Function(AppShortcut shortcut);

/// [action] as an [AppShortcutAction] result that always handles its key.
bool Function()? handles(VoidCallback? action) => action == null
    ? null
    : () {
        action();
        return true;
      };

const _conversationSteps = {
  AppShortcut.previousConversation,
  AppShortcut.nextConversation,
  AppShortcut.previousUnreadConversation,
  AppShortcut.nextUnreadConversation,
};

/// Shortcuts that open another conversation in place of the selected one.
const _replacesConversation = {
  ..._conversationSteps,
  AppShortcut.newChat,
  AppShortcut.previousCommunity,
  AppShortcut.nextCommunity,
};

/// Runs [actionFor]'s actions from a hardware keyboard while [enabled] and
/// this widget's route is the current one.
///
/// It sees keys before the focused widget, as desktop's shortcuts do, so
/// Option+Arrow steps conversations from the composer. A key it has no
/// action for, or one an input method is composing with, reaches the focused
/// widget as usual.
class AppKeyboardShortcuts extends HookWidget {
  const AppKeyboardShortcuts({
    required this.actionFor,
    required this.child,
    this.enabled = true,
    this.coverWithin,
    this.onCommunity,
    this.onBackWhenCovered,
    super.key,
  });

  final AppShortcutAction actionFor;

  /// Whether the shortcuts apply here at all.
  final bool enabled;

  /// What sits inside this widget's route, on a nested navigator, over the
  /// content the shortcuts act on, or null. A sheet or dialog there owns every
  /// key; under a page, keys that would replace the conversation do nothing.
  final Route<dynamic>? Function(Route<dynamic> route)? coverWithin;

  /// Selects the community at a switcher index; returns whether one exists.
  final bool Function(int index)? onCommunity;

  /// Go back while another route covers this one. Return whether it handled
  /// the key.
  final bool Function()? onBackWhenCovered;

  final Widget child;

  @override
  Widget build(BuildContext context) {
    // The handler outlives builds; it reads the newest widget's callbacks.
    final latest = useRef(this)..value = this;
    useEffect(() {
      KeyEventResult handler(KeyEvent event) =>
          latest.value._handle(context, event);
      FocusManager.instance.addEarlyKeyEventHandler(handler);
      return () => FocusManager.instance.removeEarlyKeyEventHandler(handler);
    }, const []);
    return child;
  }

  KeyEventResult _handle(BuildContext context, KeyEvent event) {
    if (event is KeyUpEvent || !context.mounted || !enabled) {
      return KeyEventResult.ignored;
    }
    final editable = FocusManager.instance.primaryFocus?.context
        ?.findAncestorStateOfType<EditableTextState>();
    // Keys belong to an input method while it is composing text.
    if (editable != null && !editable.textEditingValue.composing.isCollapsed) {
      return KeyEventResult.ignored;
    }
    final keyboard = HardwareKeyboard.instance;
    final current = ModalRoute.of(context)?.isCurrent ?? true;
    if (!current) {
      if (AppShortcut.back.accepts(event, keyboard) &&
          (onBackWhenCovered?.call() ?? false)) {
        return KeyEventResult.handled;
      }
      return KeyEventResult.ignored;
    }
    final route = ModalRoute.of(context);
    final cover = route == null ? null : coverWithin?.call(route);
    if (cover is PopupRoute) return KeyEventResult.ignored;
    final community = communityShortcutIndex(event, keyboard);
    if (community != null) {
      if (cover != null) return KeyEventResult.ignored;
      return onCommunity?.call(community) ?? false
          ? KeyEventResult.handled
          : KeyEventResult.ignored;
    }
    for (final shortcut in AppShortcut.values) {
      if (!shortcut.accepts(event, keyboard)) continue;
      if (cover != null && _replacesConversation.contains(shortcut)) {
        return KeyEventResult.ignored;
      }
      // Like desktop, a text field other than the composer keeps Option+Arrow.
      if (_conversationSteps.contains(shortcut) &&
          editable != null &&
          _inFieldOutsideComposer(editable)) {
        return KeyEventResult.ignored;
      }
      final action = switch (shortcut) {
        AppShortcut.help => handles(() => showKeyboardShortcutsHelp(context)),
        _ => actionFor(shortcut),
      };
      return action?.call() ?? false
          ? KeyEventResult.handled
          : KeyEventResult.ignored;
    }
    return KeyEventResult.ignored;
  }
}

/// Readable key names for a binding, such as `⌘ K` or `Ctrl K`.
String describeShortcut(SingleActivator binding) {
  final activator = modifierActivator(binding);
  final apple = commandIsShortcutModifier;
  final trigger = switch (activator.trigger) {
    LogicalKeyboardKey.arrowUp => '↑',
    LogicalKeyboardKey.arrowDown => '↓',
    LogicalKeyboardKey.comma => ',',
    LogicalKeyboardKey.slash => '/',
    LogicalKeyboardKey.bracketLeft => '[',
    LogicalKeyboardKey.bracketRight => ']',
    final key => key.keyLabel.toUpperCase(),
  };
  return [
    if (activator.control) apple ? '⌃' : 'Ctrl',
    if (activator.alt) apple ? '⌥' : 'Alt',
    if (activator.shift) apple ? '⇧' : 'Shift',
    if (activator.meta) '⌘',
    trigger,
  ].join(apple ? '' : '+');
}

/// Lists the app's keyboard shortcuts, as desktop's Mod+/ does.
Future<void> showKeyboardShortcutsHelp(BuildContext context) {
  final mod = commandIsShortcutModifier ? '⌘' : 'Ctrl+';
  final rows = [
    for (final shortcut in AppShortcut.values)
      // Shift turns brackets into braces; list each chord once.
      (shortcut.title, describeShortcut(shortcut.bindings.first)),
    ('Switch to community 1–9', '${mod}1–9'),
    ('Send message', commandIsShortcutModifier ? 'Return' : 'Enter'),
    ('New line', commandIsShortcutModifier ? '⇧Return' : 'Shift+Enter'),
    ('Bold', describeShortcut(_composerBinding(LogicalKeyboardKey.keyB))),
    ('Italic', describeShortcut(_composerBinding(LogicalKeyboardKey.keyI))),
    (
      'Strikethrough',
      describeShortcut(_composerBinding(LogicalKeyboardKey.keyX, shift: true)),
    ),
    ('Code', describeShortcut(_composerBinding(LogicalKeyboardKey.keyE))),
    (
      'Code block',
      describeShortcut(_composerBinding(LogicalKeyboardKey.keyC, alt: true)),
    ),
  ];
  return showBuzzModalBottomSheet<void>(
    context: context,
    title: 'Keyboard shortcuts',
    isScrollControlled: true,
    useRootNavigator: true,
    builder: (context) => ListView(
      key: const ValueKey('keyboard-shortcuts-help'),
      shrinkWrap: true,
      children: [
        for (final (title, keys) in rows)
          ListTile(
            dense: true,
            title: Text(title),
            trailing: Text(
              keys,
              style: context.textTheme.bodyMedium?.copyWith(
                color: context.colors.onSurfaceVariant,
                fontFeatures: const [FontFeature.tabularFigures()],
              ),
            ),
          ),
      ],
    ),
  );
}

SingleActivator _composerBinding(
  LogicalKeyboardKey key, {
  bool shift = false,
  bool alt = false,
}) => SingleActivator(key, meta: true, shift: shift, alt: alt);
