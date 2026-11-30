import 'dart:async';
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

  test(
    'selects full media, keeps a separate preview and reports only on send',
    () async {
      final paths = <String>[];
      final client = MockClient((request) async {
        paths.add(request.url.path);
        switch (request.url.path) {
          case '/info':
            return http.Response(jsonEncode(capability), 200);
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
        Uri.parse('https://picker.example'),
        client,
        'en',
        'anon',
        (_, _) => 'signature',
      );
      expect(await session.discover(), isTrue);
      await session.search(1, 'cat');
      await session.search(2, 'cat');
      final picked = session.selection('cat')!;
      expect(picked.url, 'https://cdn.example/full.gif');
      expect(picked.preview, 'https://cdn.example/preview.webp');
      session.close();
      expect(paths, ['/info', '/search']);
      await picked.reportShare();
      expect(paths.last, '/share');
    },
  );

  test('unsupported relay is cached and never searched', () async {
    var calls = 0;
    final client = MockClient((_) async {
      calls++;
      return http.Response('{}', 200);
    });
    for (var open = 0; open < 2; open++) {
      final session = GifPickerSession(
        Uri.parse('https://emoji-only.example'),
        client,
        'en',
        'anon',
        (_, _) => '',
      );
      expect(await session.discover(), isFalse);
      session.close();
    }
    expect(calls, 1);
  });

  test('bounds both discovery and search response bodies', () async {
    for (final oversizedInfo in [true, false]) {
      final session = GifPickerSession(
        Uri.parse('https://size-$oversizedInfo.example'),
        MockClient((request) async {
          if (!oversizedInfo && request.url.path == '/info') {
            return http.Response(jsonEncode(capability), 200);
          }
          return http.Response(' ' * (1024 * 1024 + 1), 200);
        }),
        'en',
        'anon',
        (_, _) => '',
      );
      expect(await session.discover(), !oversizedInfo);
      if (!oversizedInfo) {
        await expectLater(session.search(1, ''), throwsFormatException);
      }
      session.close();
    }
  });
  test(
    'replacement, native cancellation, and dismissal abort transport',
    () async {
      final client = _HangingSearchClient();
      final session = GifPickerSession(
        Uri.parse('https://cancel.example'),
        client,
        'en',
        'anon',
        (_, _) => '',
      );
      expect(await session.discover(), isTrue);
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
    if (request.url.path == '/info') {
      return http.StreamedResponse(
        Stream.value(
          utf8.encode(
            '{"supported_extensions":["buzz-gif"],"gif":{"provider":"klipy","search":"/search","share":"/share"}}',
          ),
        ),
        200,
      );
    }
    await (request as http.AbortableRequest).abortTrigger;
    aborted++;
    throw http.RequestAbortedException(request.url);
  }
}
