import Flutter
import UIKit

final class NativeHomeTabsFactory: NSObject, FlutterPlatformViewFactory {
  private let messenger: FlutterBinaryMessenger
  init(messenger: FlutterBinaryMessenger) { self.messenger = messenger }
  func createArgsCodec() -> FlutterMessageCodec & NSObjectProtocol { FlutterStandardMessageCodec.sharedInstance() }
  func create(withFrame frame: CGRect, viewIdentifier id: Int64, arguments args: Any?) -> FlutterPlatformView {
    if (args as? [String: Any])?["vertical"] as? Bool == true {
      return NativeRailTabs(frame: frame, id: id, arguments: args, messenger: messenger)
    }
    return NativeHomeTabs(frame: frame, id: id, arguments: args, messenger: messenger)
  }
}

private final class NativeHomeTabs: NSObject, FlutterPlatformView, UITabBarControllerDelegate {
  let host: HomeTabHost
  let channel: FlutterMethodChannel
  private var tabImages: [(item: UITabBarItem, outline: UIImage, filled: UIImage)] = []
  private let names = ["home", "messages"]

  init(frame: CGRect, id: Int64, arguments: Any?, messenger: FlutterBinaryMessenger) {
    host = HomeTabHost(frame: frame)
    channel = FlutterMethodChannel(name: "buzz/home_tabs/\(id)", binaryMessenger: messenger)
    super.init()
    let controller = host.tabs
    if #available(iOS 18.0, *) { controller.mode = .tabBar }
    if #available(iOS 17.0, *) { controller.traitOverrides.horizontalSizeClass = .compact }
    controller.viewControllers = zip(names, ["house", "message.circle"]).map { name, symbol in
      let page = UIViewController()
      page.view.backgroundColor = .clear
      let icon = NativeTabler.image(symbol, size: 24)
      let filled = UIImage(named: name == "home" ? "tabler-home-filled" : "tabler-message-circle-filled")
      page.tabBarItem = UITabBarItem(title: nil, image: icon, selectedImage: filled?.withRenderingMode(.alwaysTemplate))
      if let icon, let filled { tabImages.append((page.tabBarItem, icon, filled)) }
      page.tabBarItem.accessibilityLabel = name.capitalized
      return page
    }
    controller.delegate = self
    update(arguments)
    channel.setMethodCallHandler { [weak self] call, result in
      guard call.method == "update" else { result(FlutterMethodNotImplemented); return }
      self?.update(call.arguments)
      result(nil)
    }
  }

  private func update(_ arguments: Any?) {
    guard let values = arguments as? [String: Any] else { return }
    applyTabColors(values, to: host.tabs.tabBar, images: tabImages)
    let name = values["selected"] as? String
    if let name, let index = names.firstIndex(of: name), host.tabs.selectedIndex != index {
      host.tabs.selectedIndex = index
    }
  }

  func tabBarController(_ tabBarController: UITabBarController, didSelect viewController: UIViewController) {
    channel.invokeMethod("selected", arguments: names[tabBarController.selectedIndex])
  }

  func view() -> UIView { host }
  deinit { channel.setMethodCallHandler(nil) }
}

/// Colors the bar from Flutter's theme, which can differ from the system's.
private func applyTabColors(
  _ values: [String: Any], to bar: UITabBar,
  images: [(item: UITabBarItem, outline: UIImage, filled: UIImage)]
) {
  func color(_ key: String) -> UIColor? {
    guard let bits = (values[key] as? NSNumber)?.uint32Value else { return nil }
    return UIColor(red: CGFloat((bits >> 16) & 255) / 255, green: CGFloat((bits >> 8) & 255) / 255,
                   blue: CGFloat(bits & 255) / 255, alpha: CGFloat(bits >> 24) / 255)
  }
  guard let active = color("active"), let inactive = color("inactive") else { return }
  bar.tintColor = active
  bar.unselectedItemTintColor = inactive
  // The floating bar can override template tint for inactive items.
  for (item, outline, filled) in images {
    item.image = outline.withTintColor(inactive, renderingMode: .alwaysOriginal)
    item.selectedImage = filled.withTintColor(active, renderingMode: .alwaysOriginal)
  }
}

// UIKit owns the complete tab bar, including its glass, item hit targets and
// selection indicator. Flutter supplies the content for the selected tab.
private final class HomeTabHost: UIView {
  let tabs = UITabBarController()
  override func didMoveToWindow() {
    super.didMoveToWindow()
    if window == nil {
      tabs.willMove(toParent: nil)
      tabs.view.removeFromSuperview()
      tabs.removeFromParent()
      return
    }
    var responder: UIResponder? = self
    while let current = responder {
      if let parent = current as? UIViewController {
        parent.addChild(tabs)
        addSubview(tabs.view)
        tabs.view.backgroundColor = .clear
        tabs.didMove(toParent: parent)
        setNeedsLayout()
        break
      }
      responder = current.next
    }
  }

  override func layoutSubviews() {
    super.layoutSubviews()
    guard tabs.view.superview === self else { return }
    // Give the controller room for its normal bottom layout, then align the
    // system bar with this platform view's safe-area-adjusted slot.
    let height: CGFloat = 240
    tabs.view.frame = CGRect(x: 0, y: bounds.height - height, width: bounds.width, height: height)
    tabs.view.layoutIfNeeded()
    let bar = tabs.tabBar.convert(tabs.tabBar.bounds, to: self)
    // The system reserves a bottom inset inside the tab bar's own bounds.
    let frame = tabs.tabBar.items?.first?.accessibilityFrame ?? .zero
    let itemCenter = frame.isEmpty ? bar.midY - 10 : convert(frame, from: nil).midY
    tabs.view.frame.origin.y += bounds.midY - itemCenter
  }
}

// Rotate only the UIKit control. Its Flutter host and hit-test frame stay vertical.
private final class RailTabBarHost: UIView {
  let bar = UITabBar()

  override init(frame: CGRect) {
    super.init(frame: frame)
    bar.transform = CGAffineTransform(rotationAngle: .pi / 2)
    bar.tintColor = .label
    bar.unselectedItemTintColor = .secondaryLabel
    // The open display is regular width, where items would center at a fixed width.
    if #available(iOS 17.0, *) { bar.traitOverrides.horizontalSizeClass = .compact }
    addSubview(bar)
  }

  required init?(coder: NSCoder) { nil }

  // Centering below needs the window's screen for the item's hit frame.
  override func didMoveToWindow() {
    super.didMoveToWindow()
    if window != nil { setNeedsLayout() }
  }

  override func layoutSubviews() {
    super.layoutSubviews()
    // The floating tab bar includes a 20-point margin at each end.
    // UIKit also reserves a bottom inset, which rotates onto the side of the rail.
    let bottomInset: CGFloat = 22
    bar.bounds = CGRect(x: 0, y: 0, width: bounds.height + 40, height: bounds.width + bottomInset)
    bar.center = CGPoint(x: bounds.midX - bottomInset / 2, y: bounds.midY)
    bar.layoutIfNeeded()
    // The accessibility frame is in screen space, which is offset from the
    // window when Split View places the app on the right.
    if let window, let item = bar.items?.first, !item.accessibilityFrame.isEmpty {
      let hitFrame = convert(item.accessibilityFrame, from: window.screen.coordinateSpace)
      bar.center.x += bounds.midX - hitFrame.midX
    }
  }
}

private final class NativeRailTabs: NSObject, FlutterPlatformView, UITabBarDelegate {
  private let host: RailTabBarHost
  private let channel: FlutterMethodChannel
  private let names = ["home", "messages"]
  private var tabImages: [(item: UITabBarItem, outline: UIImage, filled: UIImage)] = []

  init(frame: CGRect, id: Int64, arguments: Any?, messenger: FlutterBinaryMessenger) {
    host = RailTabBarHost(frame: frame)
    channel = FlutterMethodChannel(name: "buzz/home_tabs/\(id)", binaryMessenger: messenger)
    super.init()
    host.bar.items = names.enumerated().map { index, name in
      let home = index == 0
      let outline = NativeTabler.image(home ? "house" : "message.circle", size: 24)
      let filled = UIImage(named: home ? "tabler-home-filled" : "tabler-message-circle-filled")
      let item = UITabBarItem(title: nil, image: upright(outline), selectedImage: upright(filled))
      item.tag = index
      item.accessibilityLabel = name.capitalized
      // The Large Content Viewer shows the item outside the rotated bar.
      item.largeContentSizeImage = outline
      if let outline = upright(outline), let filled = upright(filled) {
        tabImages.append((item, outline, filled))
      }
      return item
    }
    host.bar.delegate = self
    update(arguments)
    channel.setMethodCallHandler { [weak self] call, result in
      guard call.method == "update" else { result(FlutterMethodNotImplemented); return }
      self?.update(call.arguments)
      result(nil)
    }
  }

  private func upright(_ icon: UIImage?) -> UIImage? {
    guard let icon else { return nil }
    return UIGraphicsImageRenderer(size: icon.size).image { renderer in
      let ctx = renderer.cgContext
      ctx.translateBy(x: icon.size.width / 2, y: icon.size.height / 2)
      ctx.rotate(by: -.pi / 2)
      icon.draw(at: CGPoint(x: -icon.size.width / 2, y: -icon.size.height / 2))
    }.withRenderingMode(.alwaysTemplate)
  }

  private func update(_ arguments: Any?) {
    guard let values = arguments as? [String: Any] else { return }
    applyTabColors(values, to: host.bar, images: tabImages)
    if let name = values["selected"] as? String, let index = names.firstIndex(of: name),
       index != host.bar.selectedItem?.tag {
      host.bar.selectedItem = host.bar.items?[index]
    }
  }

  func tabBar(_ tabBar: UITabBar, didSelect item: UITabBarItem) {
    channel.invokeMethod("selected", arguments: names[item.tag])
  }

  func view() -> UIView { host }
  deinit { channel.setMethodCallHandler(nil) }
}
