part of '../media_viewer_page.dart';

class MediaVideoViewerPage extends HookConsumerWidget {
  final ValueChanged<int>? onSwipe;
  final ValueChanged<double>? onPageDrag;
  final Map<CustomSemanticsAction, VoidCallback>? pagingSemanticsActions;
  final bool active;
  final double pageOpacity;
  final String videoUrl;
  final String? posterUrl;
  final VoidCallback? onReply;

  static const _dismissThreshold = 100.0;
  static const _dismissVelocity = 700.0;
  static const _backgroundFadeDivisor = 300.0;

  const MediaVideoViewerPage({
    super.key,
    required this.videoUrl,
    this.onSwipe,
    this.onPageDrag,
    this.pagingSemanticsActions,
    this.active = true,
    this.pageOpacity = 1,
    this.posterUrl,
    this.onReply,
  });

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final controller = useState<VideoPlayerController?>(null);
    // Tracks a VideoPlayerController that has been created (i.e. platform
    // resources allocated via createWithOptions()) but whose initialize()+play()
    // chain has not yet completed or failed.  The effect cleanup path disposes
    // this directly so a close-during-init does not leak the native player,
    // even when the async chain is suspended waiting for the initialized event
    // or for play() to return.
    final pendingController = useRef<VideoPlayerController?>(null);
    final activePage = useRef(active)..value = active;
    useEffect(() {
      final player = controller.value;
      if (player != null) unawaited(active ? player.play() : player.pause());
      return null;
    }, [active]);
    final videoFile = useRef<File?>(null);
    final downloadRequestAbort = useRef<Completer<void>?>(null);
    final downloadSubscription = useRef<StreamSubscription<List<int>>?>(null);
    final downloadSink = useRef<IOSink?>(null);
    final initializeFuture = useState<Future<void>?>(null);
    final error = useState<String?>(null);
    final dragOffset = useState(0.0);
    final isDragging = useState(false);
    final snapBackController = useAnimationController(
      duration: const Duration(milliseconds: 200),
    );

    Future<void> deleteVideoFile() async {
      final file = videoFile.value;
      videoFile.value = null;
      if (file == null) return;
      try {
        if (await file.exists()) await file.delete();
      } on FileSystemException {
        // Temporary storage cleanup should not make closing the viewer fail.
      }
    }

    useEffect(() {
      var disposed = false;
      Future<void> initializeVideo() async {
        final auth = ref.read(mediaGetAuthServiceProvider);
        final uri = Uri.parse(videoUrl);

        // All platforms: download to an authenticated local file so the proof
        // is bound at request time rather than frozen into controller headers.
        // (iOS already used this path; Android previously used streaming headers
        // but video_player_android 2.9.5 freezes those headers into static
        // DefaultHttpDataSource request properties — a proof minted at
        // controller creation time becomes stale after 60 s, causing seeks
        // outside the buffer to fail with expiry rejection.)
        try {
          final client = ref.read(mediaHttpClientProvider);
          final requestAbort = Completer<void>();
          downloadRequestAbort.value = requestAbort;
          final request = http.AbortableStreamedRequest(
            'GET',
            uri,
            abortTrigger: requestAbort.future,
          )..headers.addAll(auth.headersFor(videoUrl));
          // A GET carries no request body.  StreamedRequest's sink MUST be
          // closed to signal end-of-stream: IOClient.send() awaits
          // stream.pipe(ioRequest) before returning a response, and pipe
          // blocks until the source stream ends.  Without close(), every
          // download hangs in loading until the request is aborted.
          // close() is unawaited because it may not complete until after
          // the pipe is in progress (streamed_request.dart:15-29).
          unawaited(request.sink.close());
          late final http.StreamedResponse response;
          try {
            response = await client.send(request);
          } finally {
            if (downloadRequestAbort.value == requestAbort) {
              downloadRequestAbort.value = null;
            }
          }
          if (disposed) {
            await _cancelVideoResponse(response);
            return;
          }
          if (response.statusCode < 200 || response.statusCode >= 300) {
            // Cancel (not drain) the error-body stream so a stalled server body
            // cannot hold the download open.  `drain()` waits for the upstream
            // to close the stream; `_cancelVideoResponse` subscribes and
            // immediately cancels, which closes the underlying connection without
            // waiting for the full response body [F2r(b)].
            await _cancelVideoResponse(response);
            throw HttpException(
              'Video download failed (${response.statusCode})',
              uri: uri,
            );
          }

          final responseSubscription = response.stream.listen(null)..pause();
          downloadSubscription.value = responseSubscription;
          final directory = await getTemporaryDirectory();
          if (disposed) {
            await responseSubscription.cancel();
            if (downloadSubscription.value == responseSubscription) {
              downloadSubscription.value = null;
            }
            return;
          }
          final file = File(
            '${directory.path}${Platform.pathSeparator}'
            'buzz-video-${DateTime.now().microsecondsSinceEpoch}'
            '${_videoFileExtension(uri)}',
          );
          videoFile.value = file;
          final sink = file.openWrite();
          downloadSink.value = sink;
          final completed = Completer<void>();
          responseSubscription
            ..onData(sink.add)
            ..onError((Object error, StackTrace stackTrace) async {
              await sink.close();
              if (!completed.isCompleted) {
                completed.completeError(error, stackTrace);
              }
            })
            ..onDone(() async {
              await sink.close();
              if (!completed.isCompleted) completed.complete();
            })
            ..resume();
          await completed.future;
          downloadSubscription.value = null;
          downloadSink.value = null;
          if (disposed) {
            await deleteVideoFile();
            return;
          }

          final localController = VideoPlayerController.file(file);
          // Register as pending BEFORE the first async suspension
          // (initialize()) so the effect cleanup can always reach it.
          // video_player 2.11.1 allocates the native player synchronously
          // inside createWithOptions() before _creatingCompleter completes;
          // a close arriving at any point after this line will find the
          // controller in pendingController and dispose it correctly.
          pendingController.value = localController;
          // Own the controller before any async suspension so a failed
          // initialize() or play() — or a disposal that races with init —
          // can always call dispose() unconditionally [F2r(a)].
          // video_player 2.11.1 completes the init future with an error on
          // native failure but does NOT dispose the player; Android 2.9.5
          // retains the native player until explicit disposal.  Without this
          // wrapper, a PlatformException from initialize() unwinds to the
          // outer catch where controller.value is still null, so the cleanup
          // teardown's `if (activeController != null)` guard silently skips
          // disposal — leaking the native player and its event subscription.
          try {
            await localController.initialize();
            if (disposed) {
              // Effect cleanup will also see pendingController.value and
              // dispose it; clear the ref here to avoid a double-dispose.
              pendingController.value = null;
              await localController.dispose();
              await deleteVideoFile();
              return;
            }
            if (activePage.value) await localController.play();
            if (disposed) {
              pendingController.value = null;
              await localController.dispose();
              await deleteVideoFile();
              return;
            }
            pendingController.value = null;
            controller.value = localController;
          } catch (_) {
            // Start disposal without awaiting it, then rethrow immediately.
            //
            // video_player 2.11.1 initialize() creates _creatingCompleter at
            // the top of the method, then awaits createWithOptions() before
            // completing it (video_player.dart:546,587-590).  If
            // createWithOptions() itself throws, _creatingCompleter is never
            // completed, and dispose() waits on it unconditionally at :682-683.
            // Awaiting dispose() here would therefore deadlock: the outer catch
            // never sets error.value, the error UI is never shown, and the
            // viewer is left in an infinite loading state.
            //
            // Note: if createWithOptions() throws, _creatingCompleter is never
            // completed, so the unawaited disposal stalls at the same wait.
            // This bypasses the deadlock for the outer catch but does not
            // release the native player in the create-failure case.  After a
            // successful create, _creatingCompleter is completed at :590, so
            // the detached disposal runs normally; errors from that detached
            // future are caught and logged below rather than becoming uncaught
            // async errors [F2r(d)].
            pendingController.value = null;
            unawaited(
              localController.dispose().catchError((Object disposeError) {
                debugPrint(
                  '[VideoViewer] dispose() failed after load error: $disposeError',
                );
              }),
            );
            rethrow;
          }
        } catch (loadError) {
          if (!disposed) error.value = loadError.toString();
        }
      }

      initializeFuture.value = initializeVideo();
      return () {
        disposed = true;
        final activeRequestAbort = downloadRequestAbort.value;
        if (activeRequestAbort != null && !activeRequestAbort.isCompleted) {
          activeRequestAbort.complete();
        }
        unawaited(downloadSubscription.value?.cancel() ?? Future.value());
        unawaited(downloadSink.value?.close() ?? Future.value());
        // Dispose whichever controller is reachable: a controller that has
        // finished init+play and been published to controller.value, OR one
        // that is still mid-init (registered in pendingController before the
        // first await).  Exactly one of these is non-null at any moment;
        // clearing both refs prevents a double-dispose if initializeVideo()
        // races with the teardown.
        final activePending = pendingController.value;
        pendingController.value = null;
        if (activePending != null) unawaited(activePending.dispose());
        final activeController = controller.value;
        if (activeController != null) unawaited(activeController.dispose());
        unawaited(deleteVideoFile());
      };
    }, [videoUrl]);

    void animateSnapBack() {
      isDragging.value = false;
      if (MediaQuery.disableAnimationsOf(context)) {
        dragOffset.value = 0;
        return;
      }
      final tween = Tween<double>(begin: dragOffset.value, end: 0);
      void listener() => dragOffset.value = tween.evaluate(snapBackController);
      snapBackController
        ..stop()
        ..reset()
        ..addListener(listener);
      snapBackController
          .animateWith(
            SpringSimulation(
              SpringDescription.withDurationAndBounce(
                duration: const Duration(milliseconds: 260),
                bounce: 0.14,
              ),
              0,
              1,
              0,
              snapToEnd: true,
            ),
          )
          .whenCompleteOrCancel(
            () => snapBackController.removeListener(listener),
          );
    }

    Future<void> replyInThread() async {
      final callback = onReply;
      if (callback == null) return;
      final route = ModalRoute.of(context);
      controller.value?.pause();
      await Navigator.of(context).maybePop();
      await route?.completed;
      callback();
    }

    Future<void> shareVideo() async {
      final file = videoFile.value;
      if (file == null) return;
      final box = context.findRenderObject() as RenderBox?;
      final origin = box == null || !box.hasSize
          ? null
          : box.localToGlobal(Offset.zero) & box.size;
      try {
        await SharePlus.instance.share(
          ShareParams(files: [XFile(file.path)], sharePositionOrigin: origin),
        );
      } catch (error) {
        debugPrint('[VideoViewer] share failed: $error');
        if (context.mounted) {
          showBuzzToast(
            context,
            'Could not share this video.',
            kind: ToastKind.error,
          );
        }
      }
    }

    // The local file exists once the download finishes, before playback.
    final canShare = controller.value != null;
    final android = defaultTargetPlatform == TargetPlatform.android;
    final pointers = useRef(<int>{});
    final multiTouch = useRef(false);
    final filled = useState(false);
    final safe = MediaQuery.paddingOf(context);
    final scrubbing = useState(false);
    final controls = _useVideoControlsVisibility(context, controller.value);

    final viewportHeight = MediaQuery.sizeOf(context).height;
    final dragProgress = (dragOffset.value / viewportHeight).clamp(0.0, 1.0);
    final videoScale = 1 - (dragProgress * 0.1);
    final chromeOpacity =
        pageOpacity * (1 - (dragOffset.value / 160)).clamp(0.0, 1.0);
    return Scaffold(
      key: const ValueKey('message-media-video-viewer'),
      backgroundColor: Colors.black.withValues(
        alpha: (1 - (dragOffset.value / _backgroundFadeDivisor)).clamp(
          0.3,
          1.0,
        ),
      ),
      body: Listener(
        onPointerDown: (event) {
          if (pointers.value.isEmpty) multiTouch.value = false;
          pointers.value.add(event.pointer);
          if (pointers.value.length > 1) {
            multiTouch.value = true;
            isDragging.value = false;
            dragOffset.value = 0;
          }
        },
        onPointerUp: (event) => pointers.value.remove(event.pointer),
        onPointerCancel: (event) => pointers.value.remove(event.pointer),
        child: Stack(
          children: [
            Positioned.fill(
              child: Transform.translate(
                offset: Offset(0, dragOffset.value),
                child: Transform.scale(
                  scale: videoScale,
                  child: _VideoZoomSurface(
                    key: ValueKey(videoUrl),
                    onSwipe: onSwipe,
                    onPageDrag: onPageDrag,
                    pagingSemanticsActions: pagingSemanticsActions,
                    filled: filled.value,
                    onFillChanged: android
                        ? (next) => filled.value = next
                        : null,
                    onTap: controls.toggle,
                    controlsVisible: controls.visible,
                    onInteractionStart: controls.beginInteraction,
                    onInteractionEnd: controls.endInteraction,
                    onDismissStart: () {
                      snapBackController.stop();
                      isDragging.value = true;
                    },
                    onDismissUpdate: (delta) {
                      if (!isDragging.value) return;
                      dragOffset.value = (dragOffset.value + delta)
                          .clamp(0.0, viewportHeight)
                          .toDouble();
                    },
                    onDismissEnd: (velocity) {
                      isDragging.value = false;
                      if (multiTouch.value) return;
                      if (dragOffset.value > _dismissThreshold ||
                          velocity > _dismissVelocity) {
                        controller.value?.pause();
                        Navigator.of(context).maybePop();
                        return;
                      }
                      animateSnapBack();
                    },
                    onDismissCancel: () {
                      snapBackController.stop();
                      isDragging.value = false;
                      dragOffset.value = 0;
                    },
                    // The video fills the screen; the chrome overlays it and
                    // a tap on the video hides or shows it.
                    child: Center(
                      child: FutureBuilder<void>(
                        future: initializeFuture.value,
                        builder: (context, snapshot) {
                          if (error.value != null || snapshot.hasError) {
                            return const _MediaLoadFailure(
                              message: 'Failed to load video',
                              icon: BuzzIcons.videoOff,
                            );
                          }

                          final videoController = controller.value;
                          if (videoController == null ||
                              !videoController.value.isInitialized) {
                            return _VideoLoadingPoster(posterUrl: posterUrl);
                          }

                          final ratio = videoController.value.aspectRatio;
                          if (android) {
                            final inset = EdgeInsets.fromLTRB(
                              safe.left,
                              safe.top + buzzNavigationRowHeight + Grid.xs,
                              safe.right,
                              safe.bottom + 96 + 4 * Grid.xxs,
                            );
                            return LayoutBuilder(
                              builder: (context, constraints) {
                                final screen =
                                    Offset.zero & constraints.biggest;
                                final landscape = screen.width > screen.height;
                                final frame = landscape
                                    ? screen
                                    : inset.deflateRect(screen);
                                final source = Size(ratio, 1);
                                final fit = landscape
                                    ? Size(ratio * screen.height, screen.height)
                                    : applyBoxFit(
                                        BoxFit.contain,
                                        source,
                                        frame.size,
                                      ).destination;
                                final scale =
                                    screen.width / ratio > screen.height
                                    ? screen.width / ratio
                                    : screen.height;
                                final target = filled.value
                                    ? Rect.fromCenter(
                                        center: screen.center,
                                        width: ratio * scale,
                                        height: scale,
                                      )
                                    : Alignment.center.inscribe(fit, frame);
                                return SizedBox.expand(
                                  child: TweenAnimationBuilder<Rect?>(
                                    tween: RectTween(end: target),
                                    duration:
                                        MediaQuery.disableAnimationsOf(context)
                                        ? Duration.zero
                                        : const Duration(milliseconds: 240),
                                    curve: Curves.easeInOutCubic,
                                    child: VideoPlayer(videoController),
                                    builder: (context, rect, video) => Stack(
                                      children: [
                                        Positioned.fromRect(
                                          rect: rect!,
                                          child: video!,
                                        ),
                                      ],
                                    ),
                                  ),
                                );
                              },
                            );
                          }
                          return AspectRatio(
                            aspectRatio: ratio,
                            child: VideoPlayer(videoController),
                          );
                        },
                      ),
                    ),
                  ),
                ),
              ),
            ),
            if (defaultTargetPlatform == TargetPlatform.iOS)
              Positioned(
                top: 0,
                left: 0,
                right: 0,
                height:
                    MediaQuery.paddingOf(context).top +
                    IosNavigationMetrics.of(context).compactHeight,
                child: _VideoViewerChrome(
                  visible: controls.visible && !scrubbing.value,
                  dragOpacity: chromeOpacity,
                  child: Theme(
                    data: ThemeData.dark(),
                    child: IosNavigationBar(
                      title: 'Video',
                      actions: [
                        IosNavigationAction(
                          label: 'Close video viewer',
                          symbol: 'xmark',
                          onPressed: () => Navigator.of(context).maybePop(),
                        ),
                        IosNavigationAction(
                          label: 'Share video',
                          symbol: 'square.and.arrow.up',
                          onPressed: canShare
                              ? () => unawaited(shareVideo())
                              : null,
                        ),
                      ],
                    ),
                  ),
                ),
              )
            else
              Positioned(
                top: 0,
                left: 0,
                right: 0,
                child: _VideoViewerChrome(
                  visible: controls.visible && !scrubbing.value,
                  dragOpacity: chromeOpacity,
                  child: Theme(
                    data: ThemeData.dark(),
                    child: NavigationBackdrop(
                      active: defaultTargetPlatform != TargetPlatform.android,
                      child: SafeArea(
                        bottom: false,
                        child: Align(
                          alignment: AlignmentDirectional.centerEnd,
                          child: Padding(
                            padding: EdgeInsetsDirectional.only(
                              top: android ? Grid.xxs : Grid.sm,
                              end: android ? Grid.xs : Grid.sm,
                            ),
                            child: Row(
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                _MediaViewerCircleButton(
                                  key: const ValueKey(
                                    'message-media-video-viewer-share',
                                  ),
                                  icon: BuzzIcons.share,
                                  tooltip: 'Share video',
                                  overVideo: true,
                                  onPressed: canShare
                                      ? () => unawaited(shareVideo())
                                      : null,
                                ),
                                const SizedBox(width: Grid.xxs),
                                _MediaViewerCloseButton(
                                  key: const ValueKey(
                                    'message-media-video-viewer-close',
                                  ),
                                  tooltip: 'Close video viewer',
                                  overVideo: true,
                                  onPressed: () =>
                                      Navigator.of(context).maybePop(),
                                ),
                              ],
                            ),
                          ),
                        ),
                      ),
                    ),
                  ),
                ),
              ),
            if (defaultTargetPlatform == TargetPlatform.android &&
                controller.value?.value.isInitialized == true)
              Positioned.fill(
                child: Center(
                  child: _VideoViewerChrome(
                    visible: controls.visible && !scrubbing.value,
                    dragOpacity: chromeOpacity,
                    child: _AndroidVideoPlaybackControls(
                      controller: controller.value!,
                      onInteraction: controls.endInteraction,
                    ),
                  ),
                ),
              ),
            PositionedDirectional(
              bottom: 0,
              start: 0,
              end: 0,
              child: _VideoViewerChrome(
                key: const ValueKey('message-media-video-viewer-controls'),
                visible: controls.visible,
                dragOpacity: chromeOpacity,
                child: SafeArea(
                  child: _VideoViewerBottomControls(
                    onScrubChanged: (value) => scrubbing.value =
                        defaultTargetPlatform == TargetPlatform.android &&
                        value,
                    controller: controller.value,
                    onInteractionStart: controls.beginInteraction,
                    onInteractionEnd: controls.endInteraction,
                    onReply: onReply == null
                        ? null
                        : () => unawaited(replyInThread()),
                  ),
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

Future<void> _cancelVideoResponse(http.StreamedResponse response) {
  return response.stream.listen((_) {}).cancel();
}

String _videoFileExtension(Uri uri) {
  final path = uri.path;
  final extensionStart = path.lastIndexOf('.');
  if (extensionStart < 0 || extensionStart == path.length - 1) return '.mp4';
  final extension = path.substring(extensionStart);
  return RegExp(r'^\.[A-Za-z0-9]{1,10}$').hasMatch(extension)
      ? extension
      : '.mp4';
}

class _VideoLoadingPoster extends StatelessWidget {
  final String? posterUrl;

  const _VideoLoadingPoster({required this.posterUrl});

  @override
  Widget build(BuildContext context) {
    return AspectRatio(
      aspectRatio: 16 / 9,
      child: Stack(
        fit: StackFit.expand,
        children: [
          if (posterUrl != null)
            MediaImage(
              url: posterUrl!,
              fit: BoxFit.cover,
              errorBuilder: (_, _, _) => _videoPlaceholder(context),
            )
          else
            _videoPlaceholder(context),
          const ColoredBox(color: Color.fromRGBO(0, 0, 0, 0.24)),
          const Center(
            child: BuzzLoadingIndicator(
              size: 44,
              color: Colors.white,
              semanticLabel: 'Loading video',
            ),
          ),
        ],
      ),
    );
  }

  Widget _videoPlaceholder(BuildContext context) {
    return ColoredBox(
      color: context.colors.surfaceContainerHighest,
      child: Icon(
        BuzzIcons.video,
        size: 40,
        color: context.colors.onSurfaceVariant,
      ),
    );
  }
}

class _AndroidVideoCarousel extends HookWidget {
  static const _previousVideo = CustomSemanticsAction(label: 'Previous video');
  static const _nextVideo = CustomSemanticsAction(label: 'Next video');

  const _AndroidVideoCarousel({
    required this.videos,
    required this.initialIndex,
    this.onSelectionChanged,
    this.onReply,
  });
  final List<({String url, String? poster})> videos;
  final int initialIndex;
  final ValueChanged<int>? onSelectionChanged;
  final VoidCallback? onReply;

  @override
  Widget build(BuildContext context) {
    final pages = usePageController(initialPage: initialIndex);
    final selected = useState(initialIndex);
    final settling = useRef(false);
    Future<void> settle(int step) async {
      if (settling.value) return;
      final next = (selected.value + step).clamp(0, videos.length - 1);
      settling.value = true;
      try {
        if (MediaQuery.disableAnimationsOf(context)) {
          pages.jumpToPage(next);
        } else {
          await pages.animateToPage(
            next,
            duration: const Duration(milliseconds: 220),
            curve: Curves.easeOutCubic,
          );
        }
        if (context.mounted && next != selected.value) {
          selected.value = next;
          onSelectionChanged?.call(next);
        }
      } finally {
        settling.value = false;
      }
    }

    return PageView.builder(
      controller: pages,
      pageSnapping: false,
      physics: const NeverScrollableScrollPhysics(),
      itemCount: videos.length,
      itemBuilder: (context, index) => AnimatedBuilder(
        animation: pages,
        builder: (context, _) {
          final distance =
              ((pages.hasClients && pages.position.hasContentDimensions
                      ? pages.page
                      : null) ??
                  initialIndex.toDouble()) -
              index;
          final active = selected.value == index;
          return ExcludeSemantics(
            excluding: !active,
            child: MediaVideoViewerPage(
              key: ValueKey(index),
              videoUrl: videos[index].url,
              posterUrl: videos[index].poster,
              active: active,
              pageOpacity: (1 - 2 * distance.abs()).clamp(0.0, 1.0),
              onReply: onReply,
              onPageDrag: (dx) {
                if (settling.value || index != selected.value) return;
                final position = pages.position;
                final width = position.viewportDimension;
                final offset = index * width - dx.clamp(1 - width, width - 1);
                pages.jumpTo(
                  offset.clamp(
                    position.minScrollExtent,
                    position.maxScrollExtent,
                  ),
                );
              },
              onSwipe: settle,
              pagingSemanticsActions: {
                if (index > 0) _previousVideo: () => unawaited(settle(-1)),
                if (index < videos.length - 1)
                  _nextVideo: () => unawaited(settle(1)),
              },
            ),
          );
        },
      ),
    );
  }
}
