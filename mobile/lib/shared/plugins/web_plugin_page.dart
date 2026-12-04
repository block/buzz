import 'package:flutter/material.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:url_launcher/url_launcher.dart';
import 'package:webview_flutter/webview_flutter.dart';

import '../community/community_provider.dart';
import '../relay/relay_author_provider.dart';
import '../relay/relay_provider.dart';
import '../relay/relay_session.dart';
import 'plugin_cache.dart';
import 'plugin_host.dart';

/// A built-in plugin: one bundled HTML page, shown full screen in a web view
/// and served by a read-only [PluginHost].
class WebPluginPage extends HookConsumerWidget {
  const WebPluginPage({
    required this.plugin,
    required this.title,
    required this.asset,
    super.key,
  });

  /// A stable id for the plugin, which keys its cache.
  final String plugin;
  final String title;

  /// The page, a Flutter asset path.
  final String asset;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final controller = useMemoized(() => _controller(ref), [plugin, asset]);
    useEffect(() => controller.dispose, [controller]);
    // Back walks the page's own history first (an open doc, say), so the page
    // needs no back button of its own.
    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) async {
        if (didPop) return;
        if (await controller.web.canGoBack()) {
          await controller.web.goBack();
        } else if (context.mounted) {
          Navigator.of(context).pop();
        }
      },
      child: Scaffold(
        appBar: AppBar(title: Text(title)),
        body: SafeArea(
          top: false,
          child: WebViewWidget(controller: controller.web),
        ),
      ),
    );
  }

  _PluginController _controller(WidgetRef ref) {
    final web = WebViewController();
    Future<PluginCache?>? cache;
    final host = PluginHost(
      session: ref.read(relaySessionProvider.notifier),
      viewer: () async {
        final community = await ref.read(activeCommunityProvider.future);
        String? relayAuthor;
        if (community != null) {
          try {
            relayAuthor = await ref.read(
              relayAuthorProvider(community.relayUrl).future,
            );
          } catch (_) {
            // Offline: the page can still show its cache.
          }
        }
        return (pubkey: ref.read(myPubkeyProvider), relayAuthor: relayAuthor);
      },
      cache: () => cache ??= () async {
        final community = await ref.read(activeCommunityProvider.future);
        final viewer = ref.read(myPubkeyProvider);
        if (community == null || viewer == null) return null;
        return PluginCache.open(
          plugin: plugin,
          community: community.id,
          viewer: viewer,
        );
      }(),
      openUrl: (url) => launchUrl(url, mode: LaunchMode.externalApplication),
      runJavaScript: web.runJavaScript,
    );
    web
      ..setJavaScriptMode(JavaScriptMode.unrestricted)
      ..setBackgroundColor(Colors.transparent)
      ..addJavaScriptChannel(
        'BuzzHost',
        onMessageReceived: (message) => host.handleMessage(message.message),
      )
      // The page never leaves its bundled file; web links go through openUrl.
      ..setNavigationDelegate(
        NavigationDelegate(
          onNavigationRequest: (request) => request.url.startsWith('file:')
              ? NavigationDecision.navigate
              : NavigationDecision.prevent,
        ),
      )
      ..loadFlutterAsset(asset);
    return _PluginController(web, host);
  }
}

class _PluginController {
  _PluginController(this.web, this.host);

  final WebViewController web;
  final PluginHost host;

  void dispose() => host.dispose();
}
