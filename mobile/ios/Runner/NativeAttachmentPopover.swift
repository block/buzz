import AVFoundation
import Flutter
import PhotosUI
import UIKit
import UniformTypeIdentifiers

@available(iOS 26.0, *)
final class NativeAttachmentPopoverViewController:
  UIViewController,
  PHPickerViewControllerDelegate,
  UIPopoverPresentationControllerDelegate,
  AVCapturePhotoCaptureDelegate
{
  private enum Surface {
    case menu
    case photos
    case camera
  }

  private let channel: FlutterMethodChannel
  private let composerBounds: CGRect
  private static let expandedGutter: CGFloat = 12
  private let expandedWidth: CGFloat
  private let maximumMenuHeight: CGFloat
  private let expandedHeight = NativeAttachmentMenuLayout.maximumHeight
  private let contentHost = UIView()
  private let glassView = UIVisualEffectView()
  private let cameraSession = AVCaptureSession()
  private let cameraOutput = AVCapturePhotoOutput()
  private let cameraQueue = DispatchQueue(
    label: "buzz.native-attachment-camera"
  )

  private var surface = Surface.menu
  private var visibleContentView: UIView?
  private var photoPickerViewController: PHPickerViewController?
  private var cameraPreviewLayer: AVCaptureVideoPreviewLayer?
  private weak var cameraPreviewView: UIView?
  private weak var photoActionButton: UIButton?
  private weak var cameraCaptureButton: UIButton?
  private var cameraDevice: AVCaptureDevice?
  private var cameraRotationCoordinator: AVCaptureDevice.RotationCoordinator?
  private var cameraRotationObservation: NSKeyValueObservation?
  private var selectionGeneration = 0
  private var selectionTask: Task<Void, Never>?
  private var selectedPhotoPaths: [String] = []
  private var cameraConfigured = false
  private var cameraIsStarting = false
  private var cameraStartupGeneration = 0
  private var cameraIsCapturing = false
  private var activeCameraCaptureID: Int64?
  private var isFinishing = false
  private var didNotifyDismissal = false
  private var menuMargins: UIEdgeInsets?
  private var keyboardDismissalOffset: CGFloat = 0
  var menuStackHeightConstraint: NSLayoutConstraint?

  var onDismiss: (() -> Void)?

  private var menuSize: CGSize {
    NativeAttachmentMenuLayout.size(
      compatibleWith: traitCollection,
      maximumHeight: maximumMenuHeight
    )
  }

  init(
    channel: FlutterMethodChannel,
    expandedWidth: CGFloat,
    composerBounds: CGRect = .zero,
    maximumMenuHeight: CGFloat = NativeAttachmentMenuLayout.maximumHeight
  ) {
    self.channel = channel
    self.composerBounds = composerBounds
    self.expandedWidth = expandedWidth
    self.maximumMenuHeight = maximumMenuHeight
    super.init(nibName: nil, bundle: nil)
    preferredContentSize = NativeAttachmentMenuLayout.size(
      compatibleWith: .current,
      maximumHeight: maximumMenuHeight
    )
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) {
    fatalError("init(coder:) has not been implemented")
  }

  override func viewDidLoad() {
    super.viewDidLoad()
    view.backgroundColor = .clear
    view.layer.cornerRadius = NativeAttachmentPopoverStyle.cornerRadius
    view.layer.cornerCurve = .continuous
    view.layer.borderColor = UIColor.black.withAlphaComponent(0.04).cgColor
    view.layer.borderWidth = NativeAttachmentPopoverStyle.borderWidth
    view.layer.shadowColor = UIColor.black.cgColor
    view.layer.shadowOpacity = NativeAttachmentPopoverStyle.shadowOpacity
    view.layer.shadowRadius = NativeAttachmentPopoverStyle.shadowRadius
    view.layer.shadowOffset = NativeAttachmentPopoverStyle.shadowOffset
    view.clipsToBounds = false

    let glassEffect = UIGlassEffect(style: .regular)
    glassEffect.isInteractive = true
    glassView.effect = glassEffect
    glassView.translatesAutoresizingMaskIntoConstraints = false
    glassView.layer.cornerRadius = NativeAttachmentPopoverStyle.cornerRadius
    glassView.layer.cornerCurve = .continuous
    glassView.clipsToBounds = true
    view.addSubview(glassView)

    contentHost.translatesAutoresizingMaskIntoConstraints = false
    contentHost.layer.cornerRadius = NativeAttachmentPopoverStyle.cornerRadius
    contentHost.layer.cornerCurve = .continuous
    contentHost.clipsToBounds = true
    view.addSubview(contentHost)
    NSLayoutConstraint.activate([
      glassView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
      glassView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
      glassView.topAnchor.constraint(equalTo: view.topAnchor),
      glassView.bottomAnchor.constraint(equalTo: view.bottomAnchor),
      contentHost.leadingAnchor.constraint(equalTo: view.leadingAnchor),
      contentHost.trailingAnchor.constraint(equalTo: view.trailingAnchor),
      contentHost.topAnchor.constraint(equalTo: view.topAnchor),
      contentHost.bottomAnchor.constraint(equalTo: view.bottomAnchor),
    ])

    let menu = makeMenuView()
    installContent(menu)
  }

  override func viewDidLayoutSubviews() {
    super.viewDidLayoutSubviews()
    view.layer.shadowPath = surface == .menu ?
      UIBezierPath(
        roundedRect: view.bounds,
        cornerRadius: NativeAttachmentPopoverStyle.cornerRadius
      ).cgPath : nil
    cameraPreviewLayer?.frame = cameraPreviewView?.bounds ?? .zero
  }

  override func viewWillDisappear(_ animated: Bool) {
    super.viewWillDisappear(animated)
    invalidateCameraCapture()
    stopCamera()
  }

  override func viewDidDisappear(_ animated: Bool) {
    super.viewDidDisappear(animated)
    // Zoom dismissal can finish without the popover delegate callback. Release
    // the bridge owner when this presentation ends, not when a child covers it.
    // Programmatic finishes deliver their selected media before notifying.
    if !isFinishing, isBeingDismissed || presentingViewController == nil {
      notifyDismissalIfNeeded()
    }
  }

  override func traitCollectionDidChange(
    _ previousTraitCollection: UITraitCollection?
  ) {
    super.traitCollectionDidChange(previousTraitCollection)
    guard
      previousTraitCollection?.preferredContentSizeCategory
        != traitCollection.preferredContentSizeCategory
    else {
      return
    }

    updateMenuLayout()
  }

  func adaptivePresentationStyle(
    for controller: UIPresentationController
  ) -> UIModalPresentationStyle {
    .none
  }

  func presentationControllerDidDismiss(
    _ presentationController: UIPresentationController
  ) {
    notifyDismissalIfNeeded()
  }

  private func updateMenuLayout() {
    menuStackHeightConstraint?.constant =
      NativeAttachmentMenuLayout.itemsHeight(
        compatibleWith: traitCollection
      )
    if surface == .menu {
      preferredContentSize = menuSize
    }
  }

  func showPhotos() {
    guard surface != .photos else { return }
    prepareForExpandedSurface()
    stopCamera()

    var configuration = PHPickerConfiguration(photoLibrary: .shared())
    configuration.filter = .any(of: [.images, .videos])
    configuration.selectionLimit = 0
    configuration.selection = .continuousAndOrdered
    configuration.preferredAssetRepresentationMode = .current
    configuration.disabledCapabilities = [
      .search,
      .stagingArea,
      .collectionNavigation,
      .selectionActions,
    ]
    configuration.edgesWithoutContentMargins = .all

    let picker = PHPickerViewController(configuration: configuration)
    picker.delegate = self
    picker.view.backgroundColor = .clear

    let container = UIView()
    container.backgroundColor = .clear
    container.clipsToBounds = true
    addChild(picker)
    picker.view.translatesAutoresizingMaskIntoConstraints = false
    container.addSubview(picker.view)
    NSLayoutConstraint.activate([
      picker.view.leadingAnchor.constraint(equalTo: container.leadingAnchor),
      picker.view.trailingAnchor.constraint(equalTo: container.trailingAnchor),
      picker.view.topAnchor.constraint(equalTo: container.topAnchor),
      picker.view.bottomAnchor.constraint(equalTo: container.bottomAnchor),
    ])
    picker.didMove(toParent: self)
    photoPickerViewController = picker

    let backButton = makeGlassControl(
      title: nil,
      symbol: "chevron.left",
      accessibilityLabel: "Back to attachment options",
      action: { [weak self] in self?.showMenu() }
    )
    let actionButton = makeGlassControl(
      title: "All Photos",
      symbol: nil,
      accessibilityLabel: "All Photos",
      prominent: true,
      action: { [weak self] in self?.performPhotoAction() }
    )
    photoActionButton = actionButton
    addBottomControls(
      to: container,
      leading: backButton,
      trailing: actionButton
    )

    transition(to: .photos, content: container)
  }

  func showCamera() {
    guard surface != .camera else { return }
    prepareForExpandedSurface()
    removePhotoPicker()

    let container = UIView()
    container.backgroundColor = .black
    let preview = UIView()
    preview.backgroundColor = .black
    preview.translatesAutoresizingMaskIntoConstraints = false
    container.addSubview(preview)
    NSLayoutConstraint.activate([
      preview.leadingAnchor.constraint(equalTo: container.leadingAnchor),
      preview.trailingAnchor.constraint(equalTo: container.trailingAnchor),
      preview.topAnchor.constraint(equalTo: container.topAnchor),
      preview.bottomAnchor.constraint(equalTo: container.bottomAnchor),
    ])
    cameraPreviewView = preview

    let placeholder = UIActivityIndicatorView(style: .large)
    placeholder.color = .white
    placeholder.startAnimating()
    placeholder.translatesAutoresizingMaskIntoConstraints = false
    preview.addSubview(placeholder)
    NSLayoutConstraint.activate([
      placeholder.centerXAnchor.constraint(equalTo: preview.centerXAnchor),
      placeholder.centerYAnchor.constraint(equalTo: preview.centerYAnchor),
    ])
    placeholder.tag = 7001

    let backButton = makeGlassControl(
      title: nil,
      symbol: "chevron.left",
      accessibilityLabel: "Back to attachment options",
      action: { [weak self] in self?.showMenu() }
    )
    let captureButton = makeCameraCaptureButton()
    cameraCaptureButton = captureButton
    addBottomControls(
      to: container,
      leading: backButton,
      center: captureButton
    )

    transition(to: .camera, content: container)
    startCamera()
  }

  private func showMenu() {
    guard surface != .menu else { return }
    invalidateCameraCapture()
    selectionGeneration += 1
    selectionTask?.cancel()
    selectionTask = nil
    Self.removeTemporaryFiles(selectedPhotoPaths)
    selectedPhotoPaths = []
    // Reject pending startup callbacks immediately, but keep the live preview
    // attached while the outgoing camera surface fades back into the menu.
    cameraStartupGeneration += 1
    cameraIsStarting = false

    let menu = makeMenuView()
    transition(
      to: .menu,
      content: menu,
      completion: { [weak self] in
        self?.stopCamera()
        self?.removePhotoPicker()
      }
    )
  }

  private func prepareForExpandedSurface() {
    if let sourceHost = popoverPresentationController?.sourceView?.superview {
      keyboardDismissalOffset = max(
        keyboardDismissalOffset,
        NativeAttachmentExpandedSurfaceBehavior.keyboardOverlap(
          containerBounds: sourceHost.bounds,
          keyboardLayoutFrame: sourceHost.keyboardLayoutGuide.layoutFrame,
          safeAreaBottom: sourceHost.safeAreaInsets.bottom
        )
      )
    }
    NativeAttachmentExpandedSurfaceBehavior.dismissKeyboard(in: view.window)
  }

  private func installContent(_ content: UIView) {
    content.translatesAutoresizingMaskIntoConstraints = false
    contentHost.addSubview(content)
    NSLayoutConstraint.activate([
      content.leadingAnchor.constraint(equalTo: contentHost.leadingAnchor),
      content.trailingAnchor.constraint(equalTo: contentHost.trailingAnchor),
      content.topAnchor.constraint(equalTo: contentHost.topAnchor),
      content.bottomAnchor.constraint(equalTo: contentHost.bottomAnchor),
    ])
    visibleContentView = content
  }

  private func transition(
    to nextSurface: Surface,
    content nextView: UIView,
    completion: (() -> Void)? = nil
  ) {
    let previousView = visibleContentView
    let isExpanding = nextSurface != .menu
    let targetSize =
      isExpanding
      ? CGSize(width: expandedWidth, height: expandedHeight)
      : menuSize

    // Lay out the destination once at its final size. The glass host clips
    // it during the morph, so Photos never reflows from menu-sized columns.
    nextView.translatesAutoresizingMaskIntoConstraints = false
    contentHost.addSubview(nextView)
    let fixedSize = [
      nextView.widthAnchor.constraint(equalToConstant: targetSize.width),
      nextView.heightAnchor.constraint(equalToConstant: targetSize.height),
    ]
    NSLayoutConstraint.activate(fixedSize + [
      nextView.leadingAnchor.constraint(equalTo: contentHost.leadingAnchor),
      nextView.bottomAnchor.constraint(equalTo: contentHost.bottomAnchor),
    ])
    contentHost.layoutIfNeeded()
    nextView.alpha = 0
    visibleContentView = nextView
    surface = nextSurface

    UIView.animate(
      withDuration: UIAccessibility.isReduceMotionEnabled ? 0 : 0.28,
      delay: 0,
      usingSpringWithDamping: 0.9,
      initialSpringVelocity: 0,
      options: [.beginFromCurrentState, .allowUserInteraction]
    ) {
      self.preferredContentSize = targetSize
      if let popover = self.popoverPresentationController {
        let extraWidth = isExpanding ? self.expandedWidth - self.composerBounds.width : 0
        let panelBounds = self.composerBounds.insetBy(dx: -extraWidth / 2, dy: 0)
        var verticalOffset = self.keyboardDismissalOffset
        if let anchor = popover.sourceView, let host = anchor.superview {
          let original = self.menuMargins ?? popover.popoverLayoutMargins
          self.menuMargins = original
          var margins = original
          margins.left -= extraWidth / 2
          margins.right -= extraWidth / 2
          if isExpanding {
            let viewport = host.window.map { host.convert($0.bounds, from: $0) } ?? host.bounds
            let targetBottom = viewport.maxY - Self.expandedGutter
            margins.bottom = host.bounds.maxY - targetBottom - host.safeAreaInsets.bottom
            verticalOffset = targetBottom - anchor.convert(panelBounds, to: host).maxY
          }
          popover.popoverLayoutMargins = margins
        }
        popover.sourceRect = NativeAttachmentPopoverAnchorLayout.sourceRect(
          composerBounds: panelBounds, panelWidth: targetSize.width,
          keyboardDismissalOffset: verticalOffset
        )
      }
      let radius = isExpanding
        ? self.expandedCornerRadius(for: targetSize)
        : NativeAttachmentPopoverStyle.cornerRadius
      for panelView in [self.view!, self.glassView, self.contentHost, nextView] {
        panelView.cornerConfiguration = .uniformCorners(radius: .fixed(radius))
      }
      nextView.clipsToBounds = true
      if isExpanding, let container = self.popoverPresentationController?.containerView {
        // Resolve UIKit's destination geometry in this animation transaction.
        // The presentation layers then travel straight to the corrected frame.
        container.setNeedsLayout()
        container.layoutIfNeeded()
        self.alignExpandedPanelToWindow()
        container.layoutIfNeeded()
      }
      // UIKit draws the popover surround outside the controller's content.
      // Apply the same silhouette to each panel-sized presentation wrapper.
      var wrapper = self.view.superview
      while let current = wrapper, current !== self.presentationController?.containerView,
        current.bounds.size == self.view.bounds.size {
        current.cornerConfiguration = .uniformCorners(radius: .fixed(radius))
        current.clipsToBounds = true
        wrapper = current.superview
      }
      previousView?.alpha = 0
      nextView.alpha = 1
      self.view.layoutIfNeeded()
    } completion: { [weak self] _ in
      previousView?.removeFromSuperview()
      // An interrupted transition must not finish a later surface's work.
      guard let self, self.visibleContentView === nextView else { return }
      NSLayoutConstraint.deactivate(fixedSize)
      NSLayoutConstraint.activate([
        nextView.trailingAnchor.constraint(equalTo: self.contentHost.trailingAnchor),
        nextView.topAnchor.constraint(equalTo: self.contentHost.topAnchor),
      ])
      completion?()
    }
  }

  private func expandedCornerRadius(for size: CGSize) -> CGFloat {
    let minimum = NativeAttachmentPopoverStyle.cornerRadius
    guard let window = popoverPresentationController?.sourceView?.window else { return minimum }

    // The popover supplies its own corner container. Resolve the radius in the
    // presenting window at the destination inset to follow the display instead.
    let anchor = popoverPresentationController?.sourceView
    let centerX = anchor?.convert(composerBounds, to: window).midX ?? window.bounds.midX
    let reference = UIView(frame: CGRect(
      x: centerX - size.width / 2,
      y: window.bounds.maxY - Self.expandedGutter - size.height,
      width: size.width, height: size.height
    ))
    reference.isUserInteractionEnabled = false
    reference.accessibilityElementsHidden = true
    reference.cornerConfiguration = .uniformCorners(radius: .containerConcentric(minimum: minimum))
    window.addSubview(reference)
    defer { reference.removeFromSuperview() }
    reference.layoutIfNeeded()
    return reference.effectiveRadius(corner: .bottomLeft)
  }

  private func alignExpandedPanelToWindow() {
    guard let popover = popoverPresentationController,
      let window = popover.sourceView?.window else { return }
    let frame = view.convert(view.bounds, to: window)
    let adjustment = window.bounds.maxY - Self.expandedGutter - frame.maxY
    guard abs(adjustment) > 1 / window.screen.scale else { return }
    popover.popoverLayoutMargins.bottom -= adjustment
    popover.sourceRect = popover.sourceRect.offsetBy(dx: 0, dy: adjustment)
    popover.containerView?.setNeedsLayout()
  }

  private func makeCameraCaptureButton() -> UIButton {
    let button = UIButton(
      primaryAction: UIAction { [weak self] _ in
        UISelectionFeedbackGenerator().selectionChanged()
        self?.capturePhoto()
      }
    )
    button.accessibilityLabel = "Take photo"
    button.translatesAutoresizingMaskIntoConstraints = false
    button.backgroundColor = UIColor.white.withAlphaComponent(0.22)
    button.layer.cornerRadius = 34
    button.layer.borderColor = UIColor.white.cgColor
    button.layer.borderWidth = 3
    let inner = UIView()
    inner.isUserInteractionEnabled = false
    inner.translatesAutoresizingMaskIntoConstraints = false
    inner.backgroundColor = .white
    inner.layer.cornerRadius = 25
    button.addSubview(inner)
    NSLayoutConstraint.activate([
      button.widthAnchor.constraint(equalToConstant: 68),
      button.heightAnchor.constraint(equalToConstant: 68),
      inner.widthAnchor.constraint(equalToConstant: 50),
      inner.heightAnchor.constraint(equalToConstant: 50),
      inner.centerXAnchor.constraint(equalTo: button.centerXAnchor),
      inner.centerYAnchor.constraint(equalTo: button.centerYAnchor),
    ])
    return button
  }

  private func addBottomControls(
    to container: UIView,
    leading: UIButton,
    center: UIButton? = nil,
    trailing: UIButton? = nil
  ) {
    leading.translatesAutoresizingMaskIntoConstraints = false
    container.addSubview(leading)
    var constraints = [
      leading.leadingAnchor.constraint(
        equalTo: container.leadingAnchor,
        constant: 24
      ),
      leading.bottomAnchor.constraint(
        equalTo: container.bottomAnchor,
        constant: -24
      ),
      leading.widthAnchor.constraint(equalToConstant: 44),
      leading.heightAnchor.constraint(equalToConstant: 44),
    ]

    if let center {
      center.translatesAutoresizingMaskIntoConstraints = false
      container.addSubview(center)
      constraints.append(
        center.centerXAnchor.constraint(equalTo: container.centerXAnchor)
      )
      constraints.append(
        center.centerYAnchor.constraint(equalTo: leading.centerYAnchor)
      )
    }
    if let trailing {
      trailing.translatesAutoresizingMaskIntoConstraints = false
      container.addSubview(trailing)
      constraints.append(
        trailing.trailingAnchor.constraint(
          equalTo: container.trailingAnchor,
          constant: -24
        )
      )
      constraints.append(
        trailing.centerYAnchor.constraint(equalTo: leading.centerYAnchor)
      )
      constraints.append(
        trailing.heightAnchor.constraint(greaterThanOrEqualToConstant: 44)
      )
    }
    NSLayoutConstraint.activate(constraints)
  }

  func picker(
    _ picker: PHPickerViewController,
    didFinishPicking results: [PHPickerResult]
  ) {
    selectionGeneration += 1
    let generation = selectionGeneration
    selectionTask?.cancel()
    selectionTask = nil
    Self.removeTemporaryFiles(selectedPhotoPaths)
    selectedPhotoPaths = []
    updatePhotoAction(count: results.count, preparing: !results.isEmpty)

    guard !results.isEmpty else { return }
    selectionTask = Task { [weak self] in
      guard let self else { return }
      var paths: [String] = []
      do {
        paths = try await PickerFilePreparation.prepare(count: results.count) {
          try await self.exportPickerResult(results[$0])
        }
        try Task.checkCancellation()
        await MainActor.run {
          guard generation == self.selectionGeneration else {
            Self.removeTemporaryFiles(paths)
            return
          }
          self.selectedPhotoPaths = paths
          self.selectionTask = nil
          self.updatePhotoAction(count: paths.count, preparing: false)
        }
      } catch is CancellationError {
        Self.removeTemporaryFiles(paths)
      } catch {
        Self.removeTemporaryFiles(paths)
        await MainActor.run {
          guard generation == self.selectionGeneration else { return }
          self.selectionTask = nil
          self.selectedPhotoPaths = []
          self.updatePhotoAction(count: 0, preparing: false)
          self.showError("Unable to prepare the selected photos.")
        }
      }
    }
  }

  private func updatePhotoAction(count: Int, preparing: Bool) {
    let title: String
    if preparing {
      title = "Preparing…"
    } else if count == 0 {
      title = "All Photos"
    } else {
      title = "Add \(count) \(count == 1 ? "item" : "items")"
    }
    guard let button = photoActionButton else { return }
    let canInteract = !preparing
    button.configuration?.title = title
    button.accessibilityLabel = title
    button.isUserInteractionEnabled = canInteract
    if canInteract {
      button.accessibilityTraits.remove(.notEnabled)
    } else {
      button.accessibilityTraits.insert(.notEnabled)
    }
  }

  private func performPhotoAction() {
    if selectedPhotoPaths.isEmpty {
      finish(method: "pickAllPhotos")
    } else {
      let paths = selectedPhotoPaths
      selectedPhotoPaths = []
      finish(
        method: "photosSelected",
        arguments: paths,
        temporaryPaths: paths
      )
    }
  }

  private func exportPickerResult(_ result: PHPickerResult) async throws
    -> String
  {
    let provider = result.itemProvider
    guard
      let typeIdentifier = provider.registeredTypeIdentifiers.first(where: {
        guard let type = UTType($0) else { return false }
        return type.conforms(to: .image) || type.conforms(to: .movie)
      })
    else {
      throw NativeAttachmentPopoverError.unsupportedImage
    }

    return try await withCheckedThrowingContinuation { continuation in
      provider.loadFileRepresentation(forTypeIdentifier: typeIdentifier) {
        sourceURL,
        error in
        if let error {
          continuation.resume(throwing: error)
          return
        }
        guard let sourceURL else {
          continuation.resume(
            throwing: NativeAttachmentPopoverError.missingFile
          )
          return
        }

        do {
          let fileExtension =
            sourceURL.pathExtension.isEmpty
            ? (UTType(typeIdentifier)?.preferredFilenameExtension ?? "jpg")
            : sourceURL.pathExtension
          let destinationURL = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathExtension(fileExtension)
          try FileManager.default.copyItem(
            at: sourceURL,
            to: destinationURL
          )
          continuation.resume(returning: destinationURL.path)
        } catch {
          continuation.resume(throwing: error)
        }
      }
    }
  }

  private static func removeTemporaryFiles(_ paths: [String]) {
    for path in paths where !path.isEmpty {
      try? FileManager.default.removeItem(atPath: path)
    }
  }

  private func startCamera() {
    guard !cameraIsStarting else { return }
    cameraIsStarting = true
    cameraStartupGeneration += 1
    let startupGeneration = cameraStartupGeneration

    switch AVCaptureDevice.authorizationStatus(for: .video) {
    case .authorized:
      configureAndStartCamera(startupGeneration: startupGeneration)
    case .notDetermined:
      AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
        DispatchQueue.main.async {
          guard
            let self,
            self.cameraStartupIsCurrent(startupGeneration)
          else { return }
          if granted {
            self.configureAndStartCamera(
              startupGeneration: startupGeneration
            )
          } else {
            self.cameraIsStarting = false
            self.showCameraUnavailable(
              "Camera access is needed to take a photo."
            )
          }
        }
      }
    default:
      cameraIsStarting = false
      showCameraUnavailable("Camera access is needed to take a photo.")
    }
  }

  private func configureAndStartCamera(startupGeneration: Int) {
    cameraQueue.async { [weak self] in
      guard let self else { return }
      do {
        if !self.cameraConfigured {
          self.cameraSession.beginConfiguration()
          defer { self.cameraSession.commitConfiguration() }
          self.cameraSession.sessionPreset = .photo
          guard
            let device = AVCaptureDevice.default(
              .builtInWideAngleCamera,
              for: .video,
              position: .back
            )
          else {
            throw NativeAttachmentPopoverError.cameraUnavailable
          }
          let input = try AVCaptureDeviceInput(device: device)
          guard self.cameraSession.canAddInput(input) else {
            throw NativeAttachmentPopoverError.cameraUnavailable
          }
          self.cameraSession.addInput(input)
          self.cameraDevice = device
          guard self.cameraSession.canAddOutput(self.cameraOutput) else {
            throw NativeAttachmentPopoverError.cameraUnavailable
          }
          self.cameraSession.addOutput(self.cameraOutput)
          self.cameraConfigured = true
        }

        if !self.cameraSession.isRunning {
          self.cameraSession.startRunning()
        }
        DispatchQueue.main.async { [weak self] in
          guard
            let self,
            self.cameraStartupIsCurrent(startupGeneration)
          else { return }
          self.cameraIsStarting = false
          self.installCameraPreview()
        }
      } catch {
        if self.cameraSession.isRunning {
          self.cameraSession.stopRunning()
        }
        DispatchQueue.main.async { [weak self] in
          guard
            let self,
            self.cameraStartupIsCurrent(startupGeneration)
          else { return }
          self.cameraIsStarting = false
          self.showCameraUnavailable("Camera isn’t available here.")
        }
      }
    }
  }

  private func cameraStartupIsCurrent(_ generation: Int) -> Bool {
    generation == cameraStartupGeneration && surface == .camera && !isFinishing
  }

  private func installCameraPreview() {
    guard surface == .camera, let previewView = cameraPreviewView else { return }
    previewView.viewWithTag(7001)?.removeFromSuperview()
    cameraPreviewLayer?.removeFromSuperlayer()

    let layer = AVCaptureVideoPreviewLayer(session: cameraSession)
    layer.videoGravity = .resizeAspectFill
    layer.frame = previewView.bounds
    previewView.layer.insertSublayer(layer, at: 0)
    cameraPreviewLayer = layer

    if let cameraDevice {
      let coordinator = AVCaptureDevice.RotationCoordinator(
        device: cameraDevice,
        previewLayer: layer
      )
      cameraRotationCoordinator = coordinator
      cameraRotationObservation = coordinator.observe(
        \.videoRotationAngleForHorizonLevelPreview,
        options: [.initial, .new]
      ) { [weak layer] coordinator, _ in
        guard let connection = layer?.connection else { return }
        let angle = coordinator.videoRotationAngleForHorizonLevelPreview
        guard connection.isVideoRotationAngleSupported(angle) else { return }
        connection.videoRotationAngle = angle
      }
    }
  }

  private func stopCamera() {
    cameraStartupGeneration += 1
    cameraIsStarting = false
    cameraRotationObservation?.invalidate()
    cameraRotationObservation = nil
    cameraRotationCoordinator = nil
    cameraPreviewLayer?.removeFromSuperlayer()
    cameraPreviewLayer = nil
    cameraQueue.async { [weak self] in
      guard let self, self.cameraSession.isRunning else { return }
      self.cameraSession.stopRunning()
    }
  }

  private func capturePhoto() {
    guard !cameraIsCapturing, cameraSession.isRunning else { return }
    cameraIsCapturing = true
    cameraCaptureButton?.isEnabled = false
    cameraCaptureButton?.transform = CGAffineTransform(
      scaleX: 0.92,
      y: 0.92
    )
    UIView.animate(
      withDuration: 0.12,
      delay: 0,
      options: [.beginFromCurrentState, .allowUserInteraction]
    ) {
      self.cameraCaptureButton?.transform = .identity
    }
    if let connection = cameraOutput.connection(with: .video),
      let cameraRotationCoordinator
    {
      let angle =
        cameraRotationCoordinator.videoRotationAngleForHorizonLevelCapture
      if connection.isVideoRotationAngleSupported(angle) {
        connection.videoRotationAngle = angle
      }
    }
    let settings = AVCapturePhotoSettings()
    activeCameraCaptureID = settings.uniqueID
    cameraOutput.capturePhoto(with: settings, delegate: self)
  }

  func photoOutput(
    _ output: AVCapturePhotoOutput,
    didFinishProcessingPhoto photo: AVCapturePhoto,
    error: Error?
  ) {
    guard error == nil, let data = photo.fileDataRepresentation() else {
      DispatchQueue.main.async { [weak self] in
        self?.completeCameraCapture(
          captureID: photo.resolvedSettings.uniqueID,
          path: nil,
          errorMessage: "Unable to capture the photo."
        )
      }
      return
    }

    DispatchQueue.global(qos: .userInitiated).async {
      do {
        let destinationURL = FileManager.default.temporaryDirectory
          .appendingPathComponent(UUID().uuidString)
          .appendingPathExtension("jpg")
        try data.write(to: destinationURL, options: .atomic)
        DispatchQueue.main.async { [weak self] in
          guard let self else {
            Self.removeTemporaryFiles([destinationURL.path])
            return
          }
          self.completeCameraCapture(
            captureID: photo.resolvedSettings.uniqueID,
            path: destinationURL.path,
            errorMessage: nil
          )
        }
      } catch {
        DispatchQueue.main.async { [weak self] in
          self?.completeCameraCapture(
            captureID: photo.resolvedSettings.uniqueID,
            path: nil,
            errorMessage: "Unable to prepare the captured photo."
          )
        }
      }
    }
  }

  @MainActor
  private func completeCameraCapture(
    captureID: Int64,
    path: String?,
    errorMessage: String?
  ) {
    guard
      captureID == activeCameraCaptureID, surface == .camera, !isFinishing
    else {
      if let path { Self.removeTemporaryFiles([path]) }
      return
    }
    activeCameraCaptureID = nil
    cameraIsCapturing = false
    cameraCaptureButton?.isEnabled = true
    if let path {
      finish(
        method: "cameraCaptured",
        arguments: path,
        temporaryPaths: [path]
      )
    } else if !isFinishing, let errorMessage {
      showError(errorMessage)
    }
  }

  private func invalidateCameraCapture() {
    activeCameraCaptureID = nil
    cameraIsCapturing = false
    cameraCaptureButton?.isEnabled = true
  }

  private func showCameraUnavailable(_ message: String) {
    guard let previewView = cameraPreviewView else { return }
    previewView.viewWithTag(7001)?.removeFromSuperview()
    let label = UILabel()
    label.text = message
    label.textColor = .white
    label.textAlignment = .center
    label.numberOfLines = 0
    label.translatesAutoresizingMaskIntoConstraints = false
    previewView.addSubview(label)
    NSLayoutConstraint.activate([
      label.centerXAnchor.constraint(equalTo: previewView.centerXAnchor),
      label.centerYAnchor.constraint(equalTo: previewView.centerYAnchor),
      label.leadingAnchor.constraint(
        greaterThanOrEqualTo: previewView.leadingAnchor,
        constant: 28
      ),
      label.trailingAnchor.constraint(
        lessThanOrEqualTo: previewView.trailingAnchor,
        constant: -28
      ),
    ])
  }

  private func showError(_ message: String) {
    let alert = UIAlertController(
      title: nil,
      message: message,
      preferredStyle: .alert
    )
    alert.addAction(UIAlertAction(title: "OK", style: .default))
    present(alert, animated: true)
  }

  private func removePhotoPicker() {
    guard let picker = photoPickerViewController else { return }
    picker.willMove(toParent: nil)
    picker.view.removeFromSuperview()
    picker.removeFromParent()
    photoPickerViewController = nil
  }

  func finish(
    method: String,
    arguments: Any? = nil,
    temporaryPaths: [String] = [],
    notifyBeforeDismissal: Bool = false
  ) {
    guard !isFinishing else {
      Self.removeTemporaryFiles(temporaryPaths)
      return
    }
    NativeAttachmentExpandedSurfaceBehavior.dismissKeyboard(in: view.window)
    isFinishing = true
    view.isUserInteractionEnabled = false
    selectionGeneration += 1
    selectionTask?.cancel()
    selectionTask = nil
    stopCamera()
    if notifyBeforeDismissal {
      channel.invokeMethod(method, arguments: arguments) { _ in
        Self.removeTemporaryFiles(temporaryPaths)
      }
    }
    dismiss(animated: true) { [weak self] in
      guard let self else {
        Self.removeTemporaryFiles(temporaryPaths)
        return
      }
      if !notifyBeforeDismissal {
        self.channel.invokeMethod(method, arguments: arguments) { _ in
          Self.removeTemporaryFiles(temporaryPaths)
        }
      }
      self.notifyDismissalIfNeeded()
    }
  }

  func dismissAndNotify() {
    guard !isFinishing else { return }
    isFinishing = true
    view.isUserInteractionEnabled = false
    selectionGeneration += 1
    selectionTask?.cancel()
    selectionTask = nil
    Self.removeTemporaryFiles(selectedPhotoPaths)
    selectedPhotoPaths = []
    stopCamera()
    dismiss(animated: true) { [weak self] in
      self?.notifyDismissalIfNeeded()
    }
  }

  private func notifyDismissalIfNeeded() {
    selectionGeneration += 1
    selectionTask?.cancel()
    selectionTask = nil
    Self.removeTemporaryFiles(selectedPhotoPaths)
    selectedPhotoPaths = []
    guard !didNotifyDismissal else { return }
    didNotifyDismissal = true
    onDismiss?()
  }
}

private enum NativeAttachmentPopoverError: Error {
  case cameraUnavailable
  case missingFile
  case unsupportedImage
}
