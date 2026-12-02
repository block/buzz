import 'dart:async';
import 'dart:convert';

import 'package:http/http.dart' as http;

import '../../relay/gif_capability.dart';
import '../../hosted/bounded_http_response.dart';

class ComposerGif {
  final String url;
  final String preview;
  final Future<void> Function() reportShare;

  final String title;
  const ComposerGif(
    this.url,
    this.preview,
    this.reportShare, {
    this.title = 'GIF',
  });

  String get markdown {
    final label = title
        .replaceAll(RegExp(r'[\[\]]'), ' ')
        .replaceAll(RegExp(r'\s+'), ' ')
        .trim();
    final source = url.replaceAll('(', '%28').replaceAll(')', '%29');
    return '![${label.isEmpty ? "GIF" : label}]($source)';
  }
}

class GifPickerSession {
  final GifEndpoints endpoints;
  final http.Client client;
  final String locale;
  final String customer;
  final String Function(Uri, List<int>) sign;
  Completer<void>? _searchAbort;
  int? _requestId;
  String? _lastQuery;
  List<Map<String, String>> _rows = const [];

  GifPickerSession(
    this.endpoints,
    this.client,
    this.locale,
    this.customer,
    this.sign,
  );

  Future<http.Response> _post(
    Uri url,
    Map<String, String> payload, {
    Future<void>? cancel,
    required int limit,
  }) {
    final bytes = utf8.encode(
      jsonEncode({...payload, 'customer_id': customer}),
    );
    final request = http.Request('POST', url)
      ..headers.addAll({
        'Content-Type': 'application/json',
        'Authorization': sign(url, bytes),
      })
      ..bodyBytes = bytes;
    return boundedHttpResponse(
      client,
      request,
      maxBytes: limit,
      timeout: const Duration(seconds: 12),
      cancel: cancel,
    );
  }

  Future<List<Map<String, String>>> search(int id, String query) async {
    query = query.trim();
    cancelSearch(_requestId);
    if (query == _lastQuery) return _rows;
    final abort = _searchAbort = Completer<void>();
    _requestId = id;
    try {
      final response = await _post(
        endpoints.search,
        {'query': query, 'locale': locale},
        cancel: abort.future,
        limit: 1024 * 1024,
      );
      if (abort.isCompleted || response.statusCode != 200) {
        throw StateError('GIF search unavailable');
      }
      final items = jsonDecode(response.body)['data']['data'] as List;
      final rows = <Map<String, String>>[];
      for (final item in items.whereType<Map>()) {
        if (item['type'] != 'gif' ||
            item['slug'] is! String ||
            item['file'] is! Map) {
          continue;
        }
        final file = item['file'];
        String? asset(List<dynamic> choices) {
          for (final choice in choices) {
            final value = choice is Map ? choice['url'] : null;
            if (value is String && Uri.tryParse(value)?.scheme == 'https') {
              return value;
            }
          }
          return null;
        }

        final full = asset([
          file['md']?['gif'],
          file['hd']?['gif'],
          file['sm']?['gif'],
          file['xs']?['gif'],
        ]);
        if (full == null) continue;
        rows.add({
          'full': full,
          'url':
              asset([
                file['sm']?['webp'],
                file['sm']?['gif'],
                file['xs']?['webp'],
                file['xs']?['gif'],
              ]) ??
              full,
          'slug': item['slug'],
          'title': item['title'] as String? ?? 'GIF',
        });
      }
      _lastQuery = query;
      return _rows = rows;
    } finally {
      if (_requestId == id) {
        _requestId = null;
        _searchAbort = null;
      }
    }
  }

  ComposerGif? selection(String slug) {
    for (final row in _rows) {
      if (row['slug'] == slug) {
        final share = endpoints.share;
        return ComposerGif(row['full']!, row['url']!, () async {
          try {
            await _post(share, {'slug': slug}, limit: 4096);
          } catch (_) {}
        }, title: row['title']!);
      }
    }
    return null;
  }

  void cancelSearch(int? id) {
    if (id == _requestId && _searchAbort?.isCompleted == false) {
      _searchAbort!.complete();
    }
  }

  void close() {
    cancelSearch(_requestId);
  }
}
