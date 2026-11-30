part of '../emoji_picker.dart';

const _nativeEmojiPickerChannel = MethodChannel('buzz/native_emoji_picker');

/// Custom emoji loads the native sheet runs at once; the rest wait in order.
const _maxNativeMediaLoads = 4;

/// Guards the process-global native method-call handler: one native sheet may
/// own it at a time. A reentrant open would replace the handler and hijack the
/// live sheet's select/dismiss callbacks, so [_presentIosEmojiPicker] coalesces
/// reentry while a presentation is in flight.
bool _iosEmojiPickerPresenting = false;

@visibleForTesting
void resetIosEmojiPickerPresentationForTest() {
  _iosEmojiPickerPresenting = false;
}

Future<void> _presentIosEmojiPicker({
  required BuildContext context,
  required void Function(String emoji) onSelect,
  VoidCallback? onDismiss,
  bool nativeEmojiOnly = false,
  ValueChanged<Uint8List>? onGifSelected,
}) async {
  // Only one native sheet owns the handler at a time. Reject a reentrant open
  // without replacing the live sheet's callbacks, and complete the rejected
  // caller so its local picker-open lifecycle is not stranded.
  if (_iosEmojiPickerPresenting) {
    onDismiss?.call();
    return;
  }
  _iosEmojiPickerPresenting = true;

  final container = ProviderScope.containerOf(context, listen: false);
  final paletteState = nativeEmojiOnly
      ? null
      : container.read(customEmojiPaletteProvider);
  final List<CustomEmoji> customEmoji;
  BuildContext? loadingSheetContext;
  var leavingLoadingSheet = false;
  var loadingCancelled = false;
  Future<void>? loadingSheet;

  if (nativeEmojiOnly) {
    customEmoji = const [];
  } else if (paletteState case AsyncData(:final value)) {
    customEmoji = value;
  } else {
    // Palette history can take the relay timeout to resolve. Give the tap an
    // immediate, cancellable surface instead of holding the global guard while
    // the composer appears unresponsive.
    final loadingSheetBuilt = Completer<void>();
    loadingSheet =
        showBuzzModalBottomSheet<void>(
          context: context,
          isScrollControlled: true,
          showCloseButton: false,
          builder: (sheetContext) {
            loadingSheetContext = sheetContext;
            if (!loadingSheetBuilt.isCompleted) loadingSheetBuilt.complete();
            return const SizedBox(
              key: Key('ios-emoji-picker-palette-loading'),
              height: 180,
              child: Center(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    CircularProgressIndicator(),
                    SizedBox(height: Grid.sm),
                    Text('Loading emoji…'),
                  ],
                ),
              ),
            );
          },
        ).whenComplete(() {
          if (leavingLoadingSheet) return;
          loadingCancelled = true;
          _iosEmojiPickerPresenting = false;
          onDismiss?.call();
        });

    try {
      customEmoji = await container.read(customEmojiPaletteProvider.future);
    } catch (_) {
      if (loadingCancelled) return;
      await loadingSheetBuilt.future;
      if (loadingCancelled) return;
      leavingLoadingSheet = true;
      if (loadingSheetContext case final sheetContext?
          when sheetContext.mounted) {
        Navigator.of(sheetContext).pop();
      }
      await loadingSheet;
      // A palette fetch failure must not strand the composer's open state: fall
      // back to the Flutter picker, which watches the palette itself.
      _iosEmojiPickerPresenting = false;
      if (context.mounted) {
        _showFlutterEmojiPicker(
          context: context,
          onSelect: onSelect,
          onDismiss: onDismiss,
          nativeEmojiOnly: nativeEmojiOnly,
        );
      }
      return;
    }

    if (loadingCancelled) return;
    await loadingSheetBuilt.future;
    if (loadingCancelled) return;
    leavingLoadingSheet = true;
    if (loadingSheetContext case final sheetContext?
        when sheetContext.mounted) {
      Navigator.of(sheetContext).pop();
    }
    await loadingSheet;
  }
  if (!context.mounted) {
    _iosEmojiPickerPresenting = false;
    return;
  }
  final recent = container.read(recentEmojiProvider);
  final mediaAuth = container.read(mediaGetAuthServiceProvider);
  final mediaClient = container.read(mediaHttpClientProvider);
  final mediaDiskCache = container.read(mediaDiskCacheProvider);
  final emojiBytes = container.read(customEmojiBytesCacheProvider);
  // Native cells cancel their image request when they scroll away.
  final mediaBytesCancels = <int, Completer<void>>{};
  // Like the native loader it replaced, start at most a few loads at once so
  // a cold custom section finishes its first emoji instead of sharing
  // bandwidth across all of them. A queued load cancelled before it starts
  // never runs.
  var activeMediaLoads = 0;
  final queuedMediaLoads = Queue<Completer<void>>();
  void releaseMediaLoad() {
    if (queuedMediaLoads.isNotEmpty) {
      queuedMediaLoads.removeFirst().complete();
    } else {
      activeMediaLoads--;
    }
  }

  final prefs = container.read(savedPrefsProvider);
  final colors = context.colors;
  final locale = Localizations.localeOf(context).toLanguageTag();
  Uri? gifSearchUri;
  Future<List<Map<String, String>>> searchGifs(String query) async {
    final config = container.read(relayConfigProvider);
    final base = Uri.parse(config.baseUrl);
    if (gifSearchUri?.origin != base.origin) gifSearchUri = null;
    if (gifSearchUri == null) {
      final response = await mediaClient
          .get(
            base.resolve('/info'),
            headers: {'Accept': 'application/nostr+json'},
          )
          .timeout(const Duration(seconds: 10));
      final info = jsonDecode(response.body);
      final descriptor = info['gif'];
      bool safe(dynamic path) =>
          path is String &&
          RegExp(r'^/[A-Za-z0-9_/-]+$').hasMatch(path) &&
          !path.contains('//');
      if (response.statusCode != 200 ||
          info['supported_extensions'] is! List ||
          !info['supported_extensions'].contains('buzz-gif') ||
          descriptor?['provider'] != 'klipy' ||
          !safe(descriptor['search']) ||
          !safe(descriptor['share'])) {
        throw StateError('GIF search unavailable');
      }
      gifSearchUri = base.resolve(descriptor['search'] as String);
    }
    final url = gifSearchUri!;
    final key = 'klipy-customer-id:${base.origin}';
    final customer = prefs.getString(key) ?? const Uuid().v4();
    await prefs.setString(key, customer);
    final body = utf8.encode(
      jsonEncode({
        'query': query.trim(),
        'locale': locale,
        'customer_id': customer,
      }),
    );
    final response = await mediaClient
        .post(
          url,
          body: body,
          headers: {
            'Content-Type': 'application/json',
            'Authorization': buildNip98AuthHeader(
              method: 'POST',
              url: url.toString(),
              bodyBytes: body,
              nsec: config.nsec,
            ),
          },
        )
        .timeout(const Duration(seconds: 12));
    if (response.statusCode != 200) throw StateError('GIF search failed');
    final items = jsonDecode(response.body)['data']['data'] as List;
    return [
      for (final item in items.whereType<Map>())
        if (item['type'] == 'gif')
          if ((item['file']?['sm']?['gif']?['url'] ??
                  item['file']?['sm']?['webp']?['url'] ??
                  item['file']?['xs']?['gif']?['url'] ??
                  item['file']?['md']?['gif']?['url'])
              case final String url when Uri.tryParse(url)?.scheme == 'https')
            {'url': url, 'title': item['title'] as String? ?? 'GIF'},
    ];
  }

  final selectionCancellation = Completer<void>();
  var dismissed = false;

  void finish() {
    if (dismissed) return;
    dismissed = true;
    selectionCancellation.complete();
    _iosEmojiPickerPresenting = false;
    _nativeEmojiPickerChannel.setMethodCallHandler(null);
    for (final cancel in mediaBytesCancels.values) {
      cancel.complete();
    }
    mediaBytesCancels.clear();
    onDismiss?.call();
  }

  _nativeEmojiPickerChannel.setMethodCallHandler((call) async {
    switch (call.method) {
      case 'gifSearch':
        if (onGifSelected == null) throw StateError('GIF search unavailable');
        return searchGifs(call.arguments as String);
      case 'selectGif':
        final url = call.arguments as String;
        if (onGifSelected == null || Uri.tryParse(url)?.scheme != 'https') {
          throw StateError('GIF selection unavailable');
        }
        final bytes =
            emojiBytes.lookup(url) ??
            await MediaImageProvider(
              url: url,
              auth: mediaAuth,
              client: mediaClient,
              diskCache: mediaDiskCache,
            ).loadEncodedBytes(cancel: selectionCancellation.future);
        if (!dismissed && context.mounted) onGifSelected(bytes);
        return null;
      case 'mediaBytes':
        // The sheet decodes custom emoji itself but loads their bytes here, so
        // each emoji downloads once into the media disk cache that chat
        // surfaces share, keyed by URL rather than by its signed request.
        final arguments = call.arguments as Map<Object?, Object?>;
        final id = arguments['id']! as int;
        final url = arguments['url']! as String;
        if (emojiBytes.lookup(url) case final Uint8List bytes) return bytes;
        final cancel = Completer<void>();
        mediaBytesCancels[id] = cancel;
        // Only downloads wait for a slot; saved emoji load at once.
        var admittedLoad = false;
        try {
          if (await mediaDiskCache?.contains(url) ?? false) {
            // Read from disk below without a slot.
          } else if (activeMediaLoads < _maxNativeMediaLoads) {
            activeMediaLoads++;
            admittedLoad = true;
          } else {
            final admitted = Completer<void>();
            queuedMediaLoads.add(admitted);
            await Future.any([admitted.future, cancel.future]);
            if (!admitted.isCompleted) {
              queuedMediaLoads.remove(admitted);
              throw StateError('Media bytes load cancelled');
            }
            admittedLoad = true;
          }
        } on Object {
          mediaBytesCancels.remove(id);
          rethrow;
        }
        try {
          final bytes = await MediaImageProvider(
            url: url,
            auth: mediaAuth,
            client: mediaClient,
            diskCache: mediaDiskCache,
          ).loadEncodedBytes(cancel: cancel.future);
          emojiBytes.remember(url, bytes);
          return bytes;
        } finally {
          mediaBytesCancels.remove(id);
          if (admittedLoad) releaseMediaLoad();
        }
      case 'cancelMediaBytes':
        final cancel = mediaBytesCancels.remove(call.arguments as int);
        cancel?.complete();
        return null;
      case 'selected':
        final emoji = call.arguments;
        if (emoji is String && emoji.isNotEmpty) onSelect(emoji);
        return null;
      case 'dismissed':
        finish();
        return null;
      case 'skinToneChanged':
        final value = call.arguments;
        if (value is int) {
          await prefs.setInt(_emojiSkinTonePrefsKey, _validSkinTone(value));
        }
        return null;
    }
  });

  try {
    final presented = await _nativeEmojiPickerChannel.invokeMethod<bool>(
      'present',
      <String, Object>{
        'customEmoji': [
          for (final emoji in customEmoji)
            <String, String>{'shortcode': emoji.shortcode, 'url': emoji.url},
        ],
        'recent': [
          for (final entry in recent)
            if (!nativeEmojiOnly || !entry.emoji.startsWith(':')) entry.emoji,
        ],
        'largeEmoji': nativeEmojiOnly,
        'showGifs': onGifSelected != null,
        'skinTone': _validSkinTone(prefs.getInt(_emojiSkinTonePrefsKey)),
        'surfaceColor': colors.surface.toARGB32(),
        'controlColor': colors.surfaceContainerHighest.toARGB32(),
        'textColor': colors.onSurface.toARGB32(),
        'secondaryTextColor': colors.onSurfaceVariant.toARGB32(),
        'accentColor': colors.primary.toARGB32(),
        'dividerColor': colors.outlineVariant.toARGB32(),
        'isDark': Theme.of(context).brightness == Brightness.dark,
      },
    );
    if (presented == true) return;
  } on MissingPluginException {
    // Older builds keep the complete Flutter picker as a safe fallback.
  } on PlatformException {
    // A native presentation failure should not remove the emoji affordance.
  }

  if (dismissed || !context.mounted) {
    // `dismissed` means finish() already released the guard; the unmounted
    // path releases it here so a future open is not blocked.
    _iosEmojiPickerPresenting = false;
    return;
  }
  dismissed = true;
  _iosEmojiPickerPresenting = false;
  _nativeEmojiPickerChannel.setMethodCallHandler(null);
  _showFlutterEmojiPicker(
    context: context,
    onSelect: onSelect,
    onDismiss: onDismiss,
    nativeEmojiOnly: nativeEmojiOnly,
  );
}
