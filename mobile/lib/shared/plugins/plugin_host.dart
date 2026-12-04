import 'dart:async';
import 'dart:convert';

import '../relay/nostr_models.dart';
import '../relay/relay_session.dart';
import 'plugin_cache.dart';

/// Who the plugin page is acting for: the viewer's pubkey and the relay's own
/// signing key (the author of relay-signed system events), when known.
typedef PluginViewer = ({String? pubkey, String? relayAuthor});

/// Serves one plugin page's `BuzzHost` requests for as long as the page is up.
///
/// The page sends `{id, method, params}` as one JSON string; the reply arrives
/// as `window.__buzzHost.reply(id, ok, value)`. Live events arrive as
/// `window.__buzzHost.event(subId, event)`, and a sync's status changes as
/// `window.__buzzHost.status(subId, status, message)`.
///
/// The host is read-only: a page can read from the relay and keep its own
/// cache, but it can't sign or publish anything.
///
/// Methods:
/// - `whoami`: `{pubkey, relayAuthor}`.
/// - `query {filters}`: the matching events.
/// - `subscribe {subId, filter, sync}`: live events for [filter]. With
///   `sync`, a NIP-AR sync that also reports `ready` (each EOSE),
///   `retrying` and `closed`.
/// - `unsubscribe {subId}`.
/// - `cacheGet` / `cacheSet {value}`: one string the page keeps across
///   launches, for this viewer in this community.
/// - `openUrl {url}`: opens a web link outside the app.
class PluginHost {
  PluginHost({
    required this.session,
    required this.viewer,
    required this.cache,
    required this.openUrl,
    required this.runJavaScript,
  });

  final RelaySessionNotifier session;
  final Future<PluginViewer> Function() viewer;

  /// The page's cache, or null when there is no active community.
  final Future<PluginCache?> Function() cache;
  final Future<void> Function(Uri url) openUrl;
  final Future<void> Function(String script) runJavaScript;

  final Map<String, void Function()> _subscriptions = {};
  bool _disposed = false;

  void dispose() {
    _disposed = true;
    for (final stop in _subscriptions.values) {
      stop();
    }
    _subscriptions.clear();
  }

  /// Handles one message from the page and replies to it.
  Future<void> handleMessage(String message) async {
    Object? id;
    try {
      final request = jsonDecode(message) as Map<String, dynamic>;
      id = request['id'];
      final params =
          (request['params'] as Map?)?.cast<String, dynamic>() ?? const {};
      final value = await _handle(request['method'] as String, params);
      await _call('reply', [id, true, value]);
    } catch (error) {
      await _call('reply', [id, false, error.toString()]);
    }
  }

  Future<Object?> _handle(String method, Map<String, dynamic> params) async {
    switch (method) {
      case 'whoami':
        final who = await viewer();
        return {'pubkey': who.pubkey, 'relayAuthor': who.relayAuthor};
      case 'query':
        final filters = (params['filters'] as List)
            .map((f) => pluginFilter((f as Map).cast<String, dynamic>()))
            .toList();
        final events = await session.queryRelay(filters);
        return events.map((e) => e.toJson()).toList();
      case 'subscribe':
        final subId = params['subId'] as String;
        final filter = pluginFilter(
          (params['filter'] as Map).cast<String, dynamic>(),
        );
        _subscriptions.remove(subId)?.call();
        void post(List<Object?> args) {
          if (_disposed) return;
          unawaited(
            _call(args.length == 1 ? 'event' : 'status', [subId, ...args]),
          );
        }

        // A sync reports each EOSE ("ready"), a retry and a terminal CLOSED,
        // so the page can commit its set at EOSE and start over once the
        // stream is no longer exact.
        final stop = params['sync'] == true
            ? await session.subscribeWithStatus(
                filter,
                (event) => post([event.toJson()]),
                resumeSince: false,
                onStatusChanged: (status) => post([status.name, null]),
                onClosed: (message) => post(['closed', message]),
              )
            : await session.subscribe(
                filter,
                (event) => post([event.toJson()]),
              );
        if (_disposed) {
          stop();
        } else {
          _subscriptions[subId] = stop;
        }
        return null;
      case 'unsubscribe':
        _subscriptions.remove(params['subId'] as String)?.call();
        return null;
      case 'cacheGet':
        return (await cache())?.read();
      case 'cacheSet':
        await (await cache())?.write(params['value'] as String);
        return null;
      case 'openUrl':
        final uri = Uri.parse(params['url'] as String);
        if (uri.scheme != 'https' && uri.scheme != 'http') {
          throw ArgumentError('Only web links open from a plugin.');
        }
        await openUrl(uri);
        return null;
      default:
        throw ArgumentError('Unknown method $method');
    }
  }

  Future<void> _call(String fn, List<Object?> args) {
    if (_disposed) return Future.value();
    return runJavaScript(
      'window.__buzzHost.$fn(${args.map(jsonEncode).join(', ')})',
    );
  }
}

const _filterFields = {
  'kinds',
  'authors',
  'ids',
  'limit',
  'since',
  'until',
  'search',
};

/// Reads a page's NIP-01 filter. Standard fields map onto [NostrFilter], `#x`
/// keys become tag predicates, and anything else (`artifact`, `consistency`)
/// passes through. A missing `limit` is 100; an explicit `limit: null` sends
/// none, as a NIP-AR sync requires.
NostrFilter pluginFilter(Map<String, dynamic> json) => NostrFilter(
  kinds: (json['kinds'] as List).cast<int>(),
  authors: (json['authors'] as List?)?.cast<String>(),
  ids: (json['ids'] as List?)?.cast<String>(),
  limit: json['limit'] as int? ?? 100,
  since: json['since'] as int?,
  until: json['until'] as int?,
  search: json['search'] as String?,
  tags: {
    for (final entry in json.entries)
      if (entry.key.startsWith('#'))
        entry.key: (entry.value as List).cast<String>(),
  },
  extensions: {
    for (final entry in json.entries)
      if (!entry.key.startsWith('#') && !_filterFields.contains(entry.key))
        entry.key: entry.value,
    if (json.containsKey('limit') && json['limit'] == null) 'limit': null,
  },
);
