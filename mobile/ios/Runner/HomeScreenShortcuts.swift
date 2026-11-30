import Flutter
import UIKit

/// Publishes Home Screen quick actions from Flutter and hands taps back to it.
///
/// A tap can arrive before Dart is listening (cold launch, or before Home
/// mounts), so until Dart first takes the buffered tap the latest one waits
/// there. After that, each tap is sent to Dart once.
final class HomeScreenShortcuts {
  static let shared = HomeScreenShortcuts()

  private static let types: Set<String> = ["new-chat", "new-dm", "message-bestie"]
  private static let icons: [String: UIApplicationShortcutIcon] = [
    "new-chat": UIApplicationShortcutIcon(systemImageName: "square.and.pencil"),
    "new-dm": UIApplicationShortcutIcon(systemImageName: "bubble.left"),
    "message-bestie": UIApplicationShortcutIcon(templateImageName: "ShortcutAgent"),
  ]

  private var channel: FlutterMethodChannel?
  private var pending: String?
  /// Whether Dart has taken the buffered tap and now receives taps directly.
  private var listening = false

  func attach(messenger: FlutterBinaryMessenger) {
    let channel = FlutterMethodChannel(name: "buzz/home_screen_shortcuts", binaryMessenger: messenger)
    self.channel = channel
    channel.setMethodCallHandler { [weak self] call, result in
      switch call.method {
      case "setItems":
        guard let items = call.arguments as? [[String: String]] else {
          result(FlutterError(code: "invalid_input", message: nil, details: nil))
          return
        }
        var shortcuts: [UIApplicationShortcutItem] = []
        for item in items {
          guard let type = item["type"], Self.types.contains(type), let title = item["title"] else {
            result(FlutterError(code: "invalid_input", message: "Unknown shortcut", details: item))
            return
          }
          shortcuts.append(
            UIApplicationShortcutItem(
              type: type, localizedTitle: title, localizedSubtitle: nil, icon: Self.icons[type], userInfo: nil))
        }
        UIApplication.shared.shortcutItems = shortcuts
        result(nil)
      case "discard":
        UIApplication.shared.shortcutItems = []
        self?.pending = nil
        result(nil)
      case "takePending":
        result(self?.pending)
        self?.pending = nil
        self?.listening = true
      default:
        result(FlutterMethodNotImplemented)
      }
    }
  }

  /// Returns false for items this bridge does not own.
  @discardableResult
  func handle(_ item: UIApplicationShortcutItem) -> Bool {
    open(item.type)
  }

  /// Runs the quick action a `buzz://shortcut/<type>` link names, while that
  /// action is published on the app icon. Returns false for other links.
  ///
  /// Home publishes the actions and signing out clears them, so a link opened
  /// while signed out can't queue an action for the next account to sign in.
  @discardableResult
  func open(_ url: URL) -> Bool {
    guard let type = ShortcutLink.type(of: url),
      UIApplication.shared.shortcutItems?.contains(where: { $0.type == type }) == true
    else { return false }
    return open(type)
  }

  /// Runs the quick action a Control Center, Lock Screen or Action button
  /// control names, while Home has a menu published on the app icon.
  ///
  /// Controls stay in place after sign-out, which clears the menu, so this
  /// drops a tap made while signed out instead of queueing it for the next
  /// account to sign in. It checks for any published item rather than this
  /// type: Home can publish a menu without Message Bestie (no Bestie yet, or
  /// before it loads), and Home still routes that tap.
  @discardableResult
  func openFromControl(_ type: String) -> Bool {
    guard UIApplication.shared.shortcutItems?.isEmpty == false else { return false }
    return open(type)
  }

  /// Runs a quick action by type. Returns false for types this bridge does
  /// not own.
  @discardableResult
  func open(_ type: String) -> Bool {
    guard Self.types.contains(type) else { return false }
    pending = type
    // Sending a tap that is also buffered could reach Dart twice: once from
    // the channel's own buffer and once from takePending.
    guard listening else { return true }
    pending = nil
    channel?.invokeMethod("open", arguments: type)
    return true
  }
}
