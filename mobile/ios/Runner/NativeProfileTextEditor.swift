import Flutter
import UIKit

// UIKit 9127.0.85 is the iOS 27.1 SDK with Duo APIs. SDK checks must
// surround runtime availability checks: older SDKs cannot resolve these symbols.

final class NativeProfileTextEditorCoordinator: NSObject,
  UIAdaptivePresentationControllerDelegate
{
  private let sectionEmojiChannel: FlutterMethodChannel
  private let channel: FlutterMethodChannel
  private weak var parentViewController: UIViewController?
  private weak var presentedController: UIViewController?
  private var pendingResult: FlutterResult?

  init(
    messenger: FlutterBinaryMessenger,
    parentViewController: UIViewController?
  ) {
    channel = FlutterMethodChannel(
      name: "buzz/profile_text_editor",
      binaryMessenger: messenger
    )
    sectionEmojiChannel = FlutterMethodChannel(name: "buzz/section_emoji", binaryMessenger: messenger)
    self.parentViewController = parentViewController
    super.init()
    channel.setMethodCallHandler { [weak self] call, result in
      self?.handle(call, result: result)
    }
  }

  private func handle(
    _ call: FlutterMethodCall,
    result: @escaping FlutterResult
  ) {
    if call.method == "presentStatus", let arguments = call.arguments as? [String: Any] {
      DispatchQueue.main.async { [weak self] in
        self?.presentStatus(arguments, result: result)
      }
      return
    }
    guard call.method == "present" || call.method == "presentChannel" || call.method == "presentProject" || call.method == "presentSection" else {
      result(FlutterMethodNotImplemented)
      return
    }
    guard
      let arguments = call.arguments as? [String: Any],
      let title = arguments["title"] as? String,
      let initialValue = arguments["initialValue"] as? String,
      let placeholder = arguments["placeholder"] as? String,
      let multiline = arguments["multiline"] as? Bool,
      let brightness = arguments["brightness"] as? String,
      let pageBackgroundArgb = arguments["pageBackgroundArgb"] as? NSNumber,
      let containerBackgroundArgb = arguments["containerBackgroundArgb"] as? NSNumber,
      let containerCornerRadius = arguments["containerCornerRadius"] as? NSNumber
    else {
      result(
        FlutterError(
          code: "invalid_arguments",
          message: "Expected profile text editor configuration.",
          details: nil
        )
      )
      return
    }
    let allowUnchangedSubmission =
      arguments["allowUnchangedSubmission"] as? Bool ?? false

    DispatchQueue.main.async { [weak self] in
      self?.present(
        title: title,
        initialValue: initialValue,
        placeholder: placeholder,
        multiline: multiline,
        brightness: brightness,
        pageBackgroundColor: UIColor(argb: pageBackgroundArgb.uint32Value),
        containerBackgroundColor: UIColor(argb: containerBackgroundArgb.uint32Value),
        containerCornerRadius: CGFloat(containerCornerRadius.doubleValue),
        requireNonEmpty: arguments["requireNonEmpty"] as? Bool ?? false,
        allowUnchangedSubmission: allowUnchangedSubmission,
        channelDescription: call.method == "presentChannel" ? arguments["description"] as? String : nil,
        originalName: arguments["originalName"] as? String,
        originalDescription: arguments["originalDescription"] as? String,
        canEditDetails: arguments["canEditDetails"] as? Bool ?? true,
        canEditCanvas: arguments["canEditCanvas"] as? Bool ?? false,
        canvasContent: arguments["canvasContent"] as? String ?? "",
        canvasLoaded: arguments["canvasLoaded"] as? Bool ?? false,
        isProjectEditor: call.method == "presentProject",
        sectionEmoji: call.method == "presentSection" ? arguments : nil,
        result: result
      )
    }
  }

  @MainActor
  private func presentStatus(_ arguments: [String: Any], result: @escaping FlutterResult) {
    guard presentedController == nil else {
      result(FlutterError(code: "already_presented", message: "An editor is already open.", details: nil))
      return
    }
    guard let presenter = topViewController(from: parentViewController ?? activeWindowRootViewController()) else {
      result(FlutterError(code: "presentation_failed", message: "Unable to present status editor.", details: nil))
      return
    }
    let editor = NativeStatusEditorViewController(
      configuration: arguments, initialThumbnail: emojiThumbnail(arguments),
      onChooseEmoji: { [weak self] completion in
        self?.channel.invokeMethod("chooseStatusEmoji", arguments: nil) { value in
          guard let selection = value as? [String: Any], let emoji = selection["emoji"] as? String else {
            completion(nil)
            return
          }
          completion((emoji, emojiThumbnail(selection)))
        }
      },
      onCancel: { [weak self] in self?.finish(value: nil) },
      onSet: { [weak self] value in self?.finish(value: value) }
    )
    let navigation = UINavigationController(rootViewController: editor)
    navigation.overrideUserInterfaceStyle = arguments["brightness"] as? String == "dark" ? .dark : .light
    if UIDevice.current.userInterfaceIdiom == .pad {
      navigation.modalPresentationStyle = .formSheet
    }
    configureDuoPlacement(navigation, presenter: presenter)
    pendingResult = result
    presentedController = navigation
    presenter.present(navigation, animated: true) { [weak self] in
      navigation.presentationController?.delegate = self
    }
  }

  @MainActor
  private func present(
    title: String,
    initialValue: String,
    placeholder: String,
    multiline: Bool,
    brightness: String,
    pageBackgroundColor: UIColor,
    containerBackgroundColor: UIColor,
    containerCornerRadius: CGFloat,
    requireNonEmpty: Bool = false,
    allowUnchangedSubmission: Bool,
    channelDescription: String?,
    originalName: String?,
    originalDescription: String?,
    canEditDetails: Bool,
    canEditCanvas: Bool,
    canvasContent: String,
    canvasLoaded: Bool,
    isProjectEditor: Bool,
    sectionEmoji: [String: Any]?,
    result: @escaping FlutterResult
  ) {
    guard presentedController == nil else {
      result(
        FlutterError(
          code: "already_presented",
          message: "A profile editor is already open.",
          details: nil
        )
      )
      return
    }
    guard
      let presenter = topViewController(
        from: parentViewController ?? activeWindowRootViewController()
      )
    else {
      result(
        FlutterError(
          code: "presentation_failed",
          message: "Unable to find a view controller for the profile editor.",
          details: nil
        )
      )
      return
    }

    let editor = NativeProfileTextEditorViewController(
      title: title,
      initialValue: initialValue,
      placeholder: placeholder,
      multiline: multiline,
      pageBackgroundColor: pageBackgroundColor,
      containerBackgroundColor: containerBackgroundColor,
      containerCornerRadius: containerCornerRadius,
      requireNonEmpty: requireNonEmpty,
      allowUnchangedSubmission: allowUnchangedSubmission,
      channelDescription: channelDescription,
      originalName: originalName,
      originalDescription: originalDescription,
      canEditDetails: canEditDetails,
      canEditCanvas: canEditCanvas,
      canvasContent: canvasContent,
      canvasLoaded: canvasLoaded,
      isProjectEditor: isProjectEditor,
      onCancel: { [weak self] in self?.finish(value: nil) },
      onSet: { [weak self] value in self?.finish(value: value) }
    )
    if let sectionEmoji {
      editor.configureSectionEmoji(sectionEmoji) { [weak self] completion in
        self?.sectionEmojiChannel.invokeMethod("choose", arguments: nil) { result in
          completion(result as? [String: Any])
        }
      }
    }
    let navigationController = UINavigationController(rootViewController: editor)
    navigationController.overrideUserInterfaceStyle = brightness == "dark"
      ? .dark
      : .light
    if UIDevice.current.userInterfaceIdiom == .pad {
      navigationController.modalPresentationStyle = .formSheet
    }

    if channelDescription != nil {
      navigationController.sheetPresentationController?.detents = [.large()]
    }

    configureDuoPlacement(navigationController, presenter: presenter)
    pendingResult = result
    presentedController = navigationController
    presenter.present(navigationController, animated: true) { [weak self] in
      navigationController.presentationController?.delegate = self
    }
  }

  @MainActor
  private func configureDuoPlacement(_ navigation: UINavigationController, presenter: UIViewController) {
    #if canImport(UIKit, _version: 9127.0.85)
    guard #available(iOS 27.1, *) else { return }
    let insets = presenter.view.safeAreaInsets
    guard insets.top == 0, insets.left > 0 || insets.right > 0 else { return }
    navigation.sheetPresentationController?.preferredPlacement =
      presenter.view.effectiveUserInterfaceLayoutDirection == .rightToLeft ? .leading : .trailing
    #endif
  }

  @MainActor
  private func finish(value: Any?) {
    guard let controller = presentedController else {
      resolve(value: value)
      return
    }
    controller.dismiss(animated: true) { [weak self] in
      self?.resolve(value: value)
    }
  }

  func presentationControllerDidDismiss(
    _ presentationController: UIPresentationController
  ) {
    resolve(value: nil)
  }

  @MainActor
  private func resolve(value: Any?) {
    let result = pendingResult
    pendingResult = nil
    presentedController = nil
    result?(value)
  }

  @MainActor
  private func activeWindowRootViewController() -> UIViewController? {
    UIApplication.shared.connectedScenes
      .compactMap { $0 as? UIWindowScene }
      .filter { $0.activationState == .foregroundActive }
      .flatMap(\.windows)
      .first(where: \.isKeyWindow)?
      .rootViewController
  }

  @MainActor
  private func topViewController(
    from viewController: UIViewController?
  ) -> UIViewController? {
    if let navigationController = viewController as? UINavigationController {
      return topViewController(from: navigationController.visibleViewController)
    }
    if let tabBarController = viewController as? UITabBarController {
      return topViewController(from: tabBarController.selectedViewController)
    }
    if let presentedViewController = viewController?.presentedViewController {
      return topViewController(from: presentedViewController)
    }
    return viewController
  }
}

final class NativeProfileTextEditorViewController:
  UITableViewController,
  UITextFieldDelegate,
  UITextViewDelegate
{
  private let initialValue: String
  private let placeholder: String
  private let multiline: Bool
  private let pageBackgroundColor: UIColor
  private let containerBackgroundColor: UIColor
  private let containerCornerRadius: CGFloat
  private let requireNonEmpty: Bool
  private let allowUnchangedSubmission: Bool
  private let onCancel: () -> Void
  private let onSet: (Any) -> Void
  private let channelDescription: String?
  private let originalName: String?
  private let originalDescription: String?
  private let canEditDetails: Bool
  private let canEditCanvas: Bool
  private let canvasContent: String
  private let canvasLoaded: Bool
  private var hasCanvas: Bool {
    canvasLoaded && !canvasContent.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }
  private let isProjectEditor: Bool
  private var hasFocusedEditor = false
  private var isChannelEditor: Bool { channelDescription != nil }

  private var originalSectionIcon: String?
  private var sectionIcon = ""
  private let emojiButton = UIButton(type: .system)

  func configureSectionEmoji(_ initial: [String: Any],
    choose: @escaping (@escaping ([String: Any]?) -> Void) -> Void) {
    originalSectionIcon = initial["icon"] as? String ?? ""
    emojiButton.accessibilityLabel = "Choose section emoji"
    emojiButton.backgroundColor = containerBackgroundColor
    emojiButton.layer.cornerRadius = 26
    emojiButton.titleLabel?.font = .systemFont(ofSize: 24)
    displaySectionSelection(initial)
    emojiButton.addAction(UIAction { [weak self] _ in
      guard let self else { return }
      self.textField.resignFirstResponder()
      self.emojiButton.isEnabled = false
      choose { [weak self] selection in
        guard let self else { return }
        self.emojiButton.isEnabled = true
        if let selection {
          self.displaySectionSelection(selection)
          self.updateNavigation()
        }
        self.textField.becomeFirstResponder()
      }
    }, for: .touchUpInside)
  }

  private func displaySectionSelection(_ selection: [String: Any]) {
    sectionIcon = selection["icon"] as? String ?? ""
    emojiButton.accessibilityValue = sectionIcon.isEmpty ? nil : sectionIcon
    let custom = sectionIcon.hasPrefix(":") && sectionIcon.hasSuffix(":")
    var image = emojiThumbnail(selection)
    if image == nil && (sectionIcon.isEmpty || custom) {
      image = UIImage(systemName: custom ? "sparkles" : "face.smiling")
    }
    emojiButton.setImage(image, for: .normal)
    emojiButton.setTitle(image == nil ? sectionIcon : nil, for: .normal)
  }

  private lazy var textField: UITextField = {
    let field = UITextField()
    field.translatesAutoresizingMaskIntoConstraints = false
    field.placeholder = placeholder
    field.text = initialValue
    field.font = .preferredFont(forTextStyle: .body)
    field.adjustsFontForContentSizeCategory = true
    field.clearButtonMode = .whileEditing
    field.returnKeyType = isChannelEditor ? .next : .done
    field.isEnabled = canEditDetails
    field.accessibilityLabel = placeholder
    field.autocapitalizationType = .sentences
    field.delegate = self
    field.addTarget(self, action: #selector(textDidChange), for: .editingChanged)
    return field
  }()

  private lazy var textView: UITextView = {
    let view = UITextView()
    view.translatesAutoresizingMaskIntoConstraints = false
    view.text = channelDescription ?? initialValue
    view.isEditable = canEditDetails
    view.accessibilityLabel = isChannelEditor ? "Description" : placeholder
    view.font = .preferredFont(forTextStyle: .body)
    view.adjustsFontForContentSizeCategory = true
    view.backgroundColor = .clear
    view.textContainerInset = .zero
    view.textContainer.lineFragmentPadding = 0
    view.autocapitalizationType = .sentences
    view.delegate = self
    return view
  }()

  private lazy var placeholderLabel: UILabel = {
    let label = UILabel()
    label.translatesAutoresizingMaskIntoConstraints = false
    label.text = isChannelEditor ? "Description" : placeholder
    label.font = .preferredFont(forTextStyle: .body)
    label.adjustsFontForContentSizeCategory = true
    label.textColor = .placeholderText
    label.numberOfLines = 0
    return label
  }()

  init(
    title: String,
    initialValue: String,
    placeholder: String,
    multiline: Bool,
    pageBackgroundColor: UIColor,
    containerBackgroundColor: UIColor,
    containerCornerRadius: CGFloat,
    requireNonEmpty: Bool = false,
    allowUnchangedSubmission: Bool,
    channelDescription: String?,
    originalName: String?,
    originalDescription: String?,
    canEditDetails: Bool,
    canEditCanvas: Bool,
    canvasContent: String,
    canvasLoaded: Bool,
    isProjectEditor: Bool,
    onCancel: @escaping () -> Void,
    onSet: @escaping (Any) -> Void
  ) {
    self.initialValue = initialValue
    self.placeholder = placeholder
    self.multiline = multiline
    self.pageBackgroundColor = pageBackgroundColor
    self.containerBackgroundColor = containerBackgroundColor
    self.containerCornerRadius = containerCornerRadius
    self.requireNonEmpty = requireNonEmpty
    self.allowUnchangedSubmission = allowUnchangedSubmission
    self.channelDescription = channelDescription
    self.originalName = originalName
    self.originalDescription = originalDescription
    self.canEditDetails = canEditDetails
    self.canEditCanvas = canEditCanvas
    self.canvasContent = canvasContent
    self.canvasLoaded = canvasLoaded
    self.isProjectEditor = isProjectEditor
    self.onCancel = onCancel
    self.onSet = onSet
    super.init(style: .insetGrouped)
    self.title = title
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) {
    fatalError("init(coder:) has not been implemented")
  }

  override func viewDidLoad() {
    super.viewDidLoad()
    view.backgroundColor = pageBackgroundColor
    tableView.backgroundColor = pageBackgroundColor
    tableView.keyboardDismissMode = .interactive
    tableView.alwaysBounceVertical = false
    NavigationTopEdge.configure(tableView, item: navigationItem)
    navigationItem.leftBarButtonItem = UIBarButtonItem(
      barButtonSystemItem: .cancel,
      target: self,
      action: #selector(cancelTapped)
    )
    navigationItem.rightBarButtonItem = UIBarButtonItem(
      title: isProjectEditor ? "Create" : (isChannelEditor ? "Save" : "Set"),
      style: .done,
      target: self,
      action: #selector(setTapped)
    )
    #if canImport(UIKit, _version: 9127.0.85)
    if #available(iOS 27.1, *) {
      navigationItem.leftBarButtonItem?.axisBehavior = .verticalPreferred
      navigationItem.rightBarButtonItem?.axisBehavior = .verticalPreferred
    }
    #endif
    updateNavigation()
  }

  override func viewDidAppear(_ animated: Bool) {
    super.viewDidAppear(animated)
    guard canEditDetails && !hasFocusedEditor else { return }
    hasFocusedEditor = true
    if multiline {
      textView.becomeFirstResponder()
    } else {
      textField.becomeFirstResponder()
    }
  }

  private var currentValue: String {
    multiline ? textView.text : (textField.text ?? "")
  }

  private var hasUnsavedChanges: Bool {
    if let originalSectionIcon, sectionIcon != originalSectionIcon { return true }
    if isProjectEditor {
      return !currentValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    if isChannelEditor {
      return allowUnchangedSubmission
        || currentValue.trimmingCharacters(in: .whitespacesAndNewlines)
          != (originalName ?? initialValue).trimmingCharacters(in: .whitespacesAndNewlines)
        || textView.text.trimmingCharacters(in: .whitespacesAndNewlines)
          != (originalDescription ?? channelDescription ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    }
    return allowUnchangedSubmission
      || currentValue.trimmingCharacters(in: .whitespacesAndNewlines)
      != initialValue.trimmingCharacters(in: .whitespacesAndNewlines)
  }

  override var isModalInPresentation: Bool {
    get { hasUnsavedChanges }
    set {}
  }

  @objc private func textDidChange() {
    updateNavigation()
  }

  func textViewDidChange(_ textView: UITextView) {
    updateNavigation()
  }

  private func updateNavigation() {
    navigationItem.rightBarButtonItem?.isEnabled = canEditDetails && hasUnsavedChanges && validText
      && (!isChannelEditor || !canonicalChannelName.isEmpty)
      && (!isProjectEditor || (
        !currentValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
          && currentValue.count <= 120
      ))
    navigationController?.isModalInPresentation = hasUnsavedChanges
    placeholderLabel.isHidden = !textView.text.isEmpty
  }

  @objc private func cancelTapped() {
    guard hasUnsavedChanges else {
      onCancel()
      return
    }
    let alert = UIAlertController(
      title: "Discard changes?",
      message: nil,
      preferredStyle: .actionSheet
    )
    alert.addAction(UIAlertAction(title: "Keep Editing", style: .cancel))
    alert.addAction(
      UIAlertAction(title: "Discard", style: .destructive) { [weak self] _ in
        self?.onCancel()
      }
    )
    if let popover = alert.popoverPresentationController {
      popover.barButtonItem = navigationItem.leftBarButtonItem
    }
    present(alert, animated: true)
  }

  private var canonicalChannelName: String {
    currentValue.trimmingCharacters(in: .whitespacesAndNewlines)
      .replacingOccurrences(of: "^#+", with: "", options: .regularExpression)
      .trimmingCharacters(in: .whitespacesAndNewlines)
  }

  private var validText: Bool {
    !requireNonEmpty || !currentValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
  }

  @objc private func setTapped() {
    guard canEditDetails && hasUnsavedChanges && validText else { return }
    if isProjectEditor {
      let name = currentValue.trimmingCharacters(in: .whitespacesAndNewlines)
      guard !name.isEmpty, currentValue.count <= 120 else { return }
      onSet(name)
    } else if isChannelEditor {
      guard !canonicalChannelName.isEmpty else { return }
      onSet(["action": "save", "name": canonicalChannelName, "description": textView.text ?? ""])
    } else if originalSectionIcon != nil {
      onSet(["name": currentValue, "icon": sectionIcon])
    } else {
      onSet(currentValue)
    }
  }

  @objc private func editCanvasTapped() {
    guard canEditCanvas else { return }
    onSet(["action": "canvas", "name": currentValue, "description": textView.text ?? ""])
  }

  private func removeCanvasTapped() {
    guard canEditCanvas && hasCanvas else { return }
    let alert = UIAlertController(
      title: "Remove canvas?",
      message: "This removes the canvas content for everyone in this conversation.",
      preferredStyle: .alert
    )
    alert.addAction(UIAlertAction(title: "Cancel", style: .cancel))
    alert.addAction(UIAlertAction(title: "Remove", style: .destructive) { [weak self] _ in
      guard let self else { return }
      self.onSet(["action": "removeCanvas", "name": self.currentValue, "description": self.textView.text ?? ""])
    })
    present(alert, animated: true)
  }

  override func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
    tableView.deselectRow(at: indexPath, animated: true)
    guard isChannelEditor && canEditCanvas else { return }
    if indexPath.section == 2 { editCanvasTapped() }
    if indexPath.section == 3 { removeCanvasTapped() }
  }

  func textFieldShouldReturn(_ textField: UITextField) -> Bool {
    if isChannelEditor {
      textView.becomeFirstResponder()
    } else {
      setTapped()
    }
    return false
  }

  override func numberOfSections(in tableView: UITableView) -> Int { isChannelEditor ? (hasCanvas && canEditCanvas ? 4 : 3) : 1 }

  override func tableView(
    _ tableView: UITableView,
    numberOfRowsInSection section: Int
  ) -> Int { 1 }

  override func tableView(
    _ tableView: UITableView,
    heightForRowAt indexPath: IndexPath
  ) -> CGFloat {
    if isChannelEditor && indexPath.section >= 2 { return UITableView.automaticDimension }
    return (isChannelEditor ? indexPath.section == 1 : multiline && indexPath.section == 0) ? 132 : 52
  }

  override func tableView(
    _ tableView: UITableView,
    cellForRowAt indexPath: IndexPath
  ) -> UITableViewCell {
    let cell = UITableViewCell(style: .default, reuseIdentifier: nil)
    cell.selectionStyle = .none
    cell.backgroundColor = containerBackgroundColor
    cell.layer.cornerRadius = containerCornerRadius
    cell.layer.cornerCurve = .continuous
    cell.clipsToBounds = true
    if isChannelEditor && indexPath.section >= 2 {
      var content = cell.defaultContentConfiguration()
      content.textProperties.font = .preferredFont(forTextStyle: .body)
      if indexPath.section == 3 {
        content.text = "Remove Canvas"
        content.textProperties.color = .systemRed
      } else if hasCanvas {
        content.text = "Canvas"
        content.secondaryText = String(canvasContent.prefix(600))
        content.secondaryTextProperties.font = .preferredFont(forTextStyle: .body)
        content.secondaryTextProperties.numberOfLines = 4
        cell.accessoryType = canEditCanvas ? .disclosureIndicator : .none
        cell.accessibilityHint = canEditCanvas ? "Opens the canvas editor" : nil
      } else {
        content.text = canvasLoaded ? "Add Canvas" : "Retry loading canvas"
        content.textProperties.color = canEditCanvas ? .label : .secondaryLabel
        cell.accessoryType = canEditCanvas ? .disclosureIndicator : .none
      }
      cell.contentConfiguration = content
      cell.selectionStyle = canEditCanvas ? .default : .none
      cell.isUserInteractionEnabled = canEditCanvas
      cell.accessibilityTraits = canEditCanvas ? .button : .staticText
    } else if isChannelEditor ? indexPath.section == 1 : multiline {
      cell.contentView.addSubview(textView)
      textView.addSubview(placeholderLabel)
      NSLayoutConstraint.activate([
        textView.leadingAnchor.constraint(equalTo: cell.contentView.layoutMarginsGuide.leadingAnchor),
        textView.trailingAnchor.constraint(equalTo: cell.contentView.layoutMarginsGuide.trailingAnchor),
        textView.topAnchor.constraint(equalTo: cell.contentView.layoutMarginsGuide.topAnchor),
        textView.bottomAnchor.constraint(equalTo: cell.contentView.layoutMarginsGuide.bottomAnchor),
        placeholderLabel.leadingAnchor.constraint(equalTo: textView.leadingAnchor),
        placeholderLabel.trailingAnchor.constraint(equalTo: textView.trailingAnchor),
        placeholderLabel.topAnchor.constraint(equalTo: textView.topAnchor),
      ])
      placeholderLabel.isHidden = !textView.text.isEmpty
    } else if originalSectionIcon != nil {
      installEmojiEditorRow(in: cell, button: emojiButton, field: textField,
                            background: containerBackgroundColor, radius: containerCornerRadius)
    } else {
      cell.contentView.addSubview(textField)
      NSLayoutConstraint.activate([
        textField.leadingAnchor.constraint(equalTo: cell.contentView.layoutMarginsGuide.leadingAnchor),
        textField.trailingAnchor.constraint(equalTo: cell.contentView.layoutMarginsGuide.trailingAnchor),
        textField.topAnchor.constraint(equalTo: cell.contentView.topAnchor),
        textField.bottomAnchor.constraint(equalTo: cell.contentView.bottomAnchor),
      ])
    }
    return cell
  }
}

private extension UIColor {
  convenience init(argb: UInt32) {
    self.init(
      red: CGFloat((argb >> 16) & 0xff) / 255,
      green: CGFloat((argb >> 8) & 0xff) / 255,
      blue: CGFloat(argb & 0xff) / 255,
      alpha: CGFloat((argb >> 24) & 0xff) / 255
    )
  }
}

private func emojiThumbnail(_ selection: [String: Any]) -> UIImage? {
  guard let bytes = selection["iconBytes"] as? FlutterStandardTypedData,
        let source = UIImage(data: bytes.data) else { return nil }
  return source.preparingThumbnail(of: CGSize(width: 26, height: 26))?.withRenderingMode(.alwaysOriginal)
}

/// Lay out the emoji control and text input used by the section and status editors.
@MainActor
func installEmojiEditorRow(in cell: UITableViewCell, button: UIButton, field: UITextField,
                           background: UIColor, radius: CGFloat? = nil) {
  cell.backgroundColor = .clear
  cell.clipsToBounds = false
  let fieldContainer: UIView
  if let radius {
    fieldContainer = UIView()
    fieldContainer.layer.cornerRadius = radius
    fieldContainer.layer.cornerCurve = .continuous
  } else {
    fieldContainer = CapsuleFieldContainer()
  }
  fieldContainer.backgroundColor = background
  field.translatesAutoresizingMaskIntoConstraints = false
  fieldContainer.addSubview(field)
  let row = UIStackView(arrangedSubviews: [button, fieldContainer])
  row.spacing = 8
  row.alignment = .center
  row.translatesAutoresizingMaskIntoConstraints = false
  cell.contentView.addSubview(row)
  NSLayoutConstraint.activate([
    row.leadingAnchor.constraint(equalTo: cell.contentView.leadingAnchor),
    row.trailingAnchor.constraint(equalTo: cell.contentView.trailingAnchor),
    row.topAnchor.constraint(equalTo: cell.contentView.topAnchor),
    row.bottomAnchor.constraint(equalTo: cell.contentView.bottomAnchor),
    button.widthAnchor.constraint(equalToConstant: 52),
    button.heightAnchor.constraint(equalToConstant: 52),
    fieldContainer.heightAnchor.constraint(equalTo: row.heightAnchor),
    field.leadingAnchor.constraint(equalTo: fieldContainer.leadingAnchor, constant: 16),
    field.trailingAnchor.constraint(equalTo: fieldContainer.trailingAnchor, constant: -16),
    field.topAnchor.constraint(equalTo: fieldContainer.topAnchor),
    field.bottomAnchor.constraint(equalTo: fieldContainer.bottomAnchor),
  ])
}

private final class CapsuleFieldContainer: UIView {
  override func layoutSubviews() {
    super.layoutSubviews()
    layer.cornerRadius = bounds.height / 2
  }
}
