import 'package:buzz/shared/relay/gif_capability.dart';
import 'dart:convert';

import 'package:buzz/shared/emoji/emoji_picker/gif_session.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';

void main() {
  const capability = {
    'supported_extensions': ['buzz-gif'],
    'gif': {'provider': 'klipy', 'search': '/search', 'share': '/share'},
  };

  final base = Uri.parse('https://picker.example');
  final supported = GifCapability(base)..update(capability);
  test(
    'selects full media, keeps a separate preview and reports only on send',
    () async {
      final paths = <String>[];
      final client = MockClient((request) async {
        paths.add(request.url.path);
        switch (request.url.path) {
          case '/search':
            return http.Response(
              jsonEncode({
                'data': {
                  'data': [
                    {
                      'type': 'gif',
                      'slug': 'cat',
                      'file': {
                        'md': {
                          'gif': {'url': 'https://cdn.example/full.gif'},
                        },
                        'sm': {
                          'webp': {'url': 'https://cdn.example/preview.webp'},
                        },
                      },
                    },
                  ],
                },
              }),
              200,
            );
          default:
            expect(jsonDecode(request.body), {
              'slug': 'cat',
              'customer_id': 'anon',
            });
            return http.Response('', 503);
        }
      });
      final session = GifPickerSession(
        supported.endpoints!,
        client,
        'en',
        'anon',
        (_, _) => 'signature',
      );
      await session.search(1, 'cat');
      await session.search(2, 'cat ');
      final picked = session.selection('cat')!;
      expect(picked.url, 'https://cdn.example/full.gif');
      expect(picked.preview, 'https://cdn.example/preview.webp');
      session.close();
      expect(paths, ['/search']);
      await picked.reportShare();
      expect(paths.last, '/share');
    },
  );

  test('unknown or disabled capability keeps the picker emoji-only', () {
    final cached = GifCapability(base);
    expect(cached.endpoints, isNull);
    cached.update(capability);
    expect(cached.endpoints, isNotNull);
    cached.update({});
    expect(cached.endpoints, isNull);
  });
  test('bounds search response size', () async {
    final session = GifPickerSession(
      supported.endpoints!,
      MockClient((_) async => http.Response(' ' * (1024 * 1024 + 1), 200)),
      'en',
      'anon',
      (_, _) => '',
    );
    await expectLater(session.search(1, ''), throwsFormatException);
    session.close();
  });
  test(
    'replacement, native cancellation, and dismissal abort transport',
    () async {
      final client = _HangingSearchClient();
      final session = GifPickerSession(
        supported.endpoints!,
        client,
        'en',
        'anon',
        (_, _) => '',
      );
      final first = expectLater(
        session.search(1, 'a'),
        throwsA(isA<http.RequestAbortedException>()),
      );
      final second = expectLater(
        session.search(2, 'ab'),
        throwsA(isA<http.RequestAbortedException>()),
      );
      session.cancelSearch(1);
      session.cancelSearch(2);
      final third = expectLater(
        session.search(3, 'abc'),
        throwsA(isA<http.RequestAbortedException>()),
      );
      session.close();
      await Future.wait([first, second, third]);
      expect(client.aborted, 3);
    },
  );
}

class _HangingSearchClient extends http.BaseClient {
  int aborted = 0;
  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) async {
    await (request as http.AbortableRequest).abortTrigger;
    aborted++;
    throw http.RequestAbortedException(request.url);
  }
}
