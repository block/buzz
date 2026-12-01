import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:buzz/shared/auth/auth_provider.dart';
import 'package:fake_async/fake_async.dart';
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/hosted/builderlab_account.dart';
import 'package:buzz/shared/hosted/hosted_relay_auth.dart';
import 'package:buzz/shared/relay/read_state_snapshot.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:pointycastle/digests/sha256.dart';

const _community = 'abcdabcd-eeee-abcd-abcd-abcdefabcdef';
const _maxBytes = 8 * 1024 * 1024;

void main() {
  final keys = nostr.Keys('1'.padLeft(64, '0'));
  Map<String, dynamic> event({
    String coordinate = 'read-state:device',
    int kind = 30078,
    int createdAt = 1800000000,
  }) =>
      jsonDecode(
            nostr.Event.from(
              kind: kind,
              content: 'opaque encrypted data',
              createdAt: createdAt,
              tags: [
                ['d', coordinate],
              ],
              secretKey: keys.secret,
            ).toJson(),
          )
          as Map<String, dynamic>;
  Map<String, dynamic> envelope({List<Object?>? events}) => {
    'read_state_snapshot': 1,
    'complete': true,
    'community_id': _community,
    'pubkey': keys.public,
    'snapshot_id': 'a' * 64,
    'events': events ?? [event()],
  };
  final discovery = jsonEncode({
    'read_state_snapshot': {
      'version': 1,
      'community_id': _community,
      'max_events': 4096,
      'max_event_array_bytes': _maxBytes,
    },
  });

  _Harness harness(http.Client client) => _Harness(keys.nsec, client);
  http.Client responseClient(Object? response) => MockClient(
    (request) async => http.Response(
      request.method == 'GET' ? discovery : jsonEncode(response),
      200,
    ),
  );

  test(
    'discovers host and sends exact unbounded signed snapshot filter',
    () async {
      final requests = <http.Request>[];
      final h = harness(
        MockClient((request) async {
          requests.add(request);
          return http.Response(
            request.method == 'GET' ? discovery : jsonEncode(envelope()),
            200,
          );
        }),
      );
      final read = await h.session.fetchReadStateSnapshot();
      expect(read.events.single.id, event()['id']);
      expect(read.delta, isFalse);
      expect(requests, hasLength(2));
      expect(requests.first.url.toString(), 'https://relay.example/');
      expect(requests.first.headers['Accept'], 'application/nostr+json');
      expect(requests.every((r) => !r.followRedirects), isTrue);
      final post = requests.last;
      expect(post.url.toString(), 'https://relay.example/query');
      expect(jsonDecode(post.body), [
        {
          'kinds': [30078],
          'authors': [keys.public],
          'read_state_snapshot': 1,
        },
      ]);
      final proof =
          jsonDecode(
                utf8.decode(
                  base64.decode(post.headers['Authorization']!.substring(6)),
                ),
              )
              as Map<String, dynamic>;
      expect(nostr.Event.fromMap(proof).isValid(), isTrue);
      final tags = proof['tags'] as List;
      expect(tags, contains(equals(['u', post.url.toString()])));
      expect(tags, contains(equals(['method', 'POST'])));
      expect(
        tags,
        contains(
          equals([
            'payload',
            SHA256Digest()
                .process(post.bodyBytes)
                .map((b) => b.toRadixString(16).padLeft(2, '0'))
                .join(),
          ]),
        ),
      );
    },
  );

  test('inflates gzip discovery and snapshot bodies', () async {
    // The query transport keeps gzip bodies compressed, and the relay's CDN
    // gzips both responses. Decoding the raw bytes failed every snapshot.
    http.StreamedResponse gzipped(String body) => http.StreamedResponse(
      Stream.value(gzip.encode(utf8.encode(body))),
      200,
      headers: {'content-type': 'application/json', 'content-encoding': 'gzip'},
    );
    final h = harness(
      _StreamClient(
        (request) async => gzipped(
          request.method == 'GET' ? discovery : jsonEncode(envelope()),
        ),
      ),
    );
    final read = await h.session.fetchReadStateSnapshot();
    expect(read.events.single.id, event()['id']);
  });

  test('rejects a gzip body that inflates past the snapshot cap', () async {
    // Transport caps see only compressed bytes; a few KB of gzip can expand
    // to many megabytes.
    final padded = utf8.encode(
      '${jsonEncode(envelope())}${' ' * 2 * readStateSnapshotMaxBytes}',
    );
    final h = harness(
      _StreamClient(
        (request) async => http.StreamedResponse(
          Stream.value(
            gzip.encode(
              request.method == 'GET' ? utf8.encode(discovery) : padded,
            ),
          ),
          200,
          headers: {'content-type': 'application/json'},
        ),
      ),
    );
    await expectLater(
      h.session.fetchReadStateSnapshot(),
      throwsA(
        isA<FormatException>().having(
          (error) => error.message,
          'message',
          contains('after inflating'),
        ),
      ),
    );
  });

  test(
    'accepts complete empty state and unrelated own kind-30078 coordinates',
    () async {
      expect(
        (await harness(
          responseClient(envelope(events: [])),
        ).session.fetchReadStateSnapshot()).events,
        isEmpty,
      );
      final events = [event(), event(coordinate: 'other-application')];
      expect(
        (await harness(
          responseClient(envelope(events: events)),
        ).session.fetchReadStateSnapshot()).events,
        hasLength(2),
      );
    },
  );

  test('reads only changes after a cursor from the same scope', () async {
    final posts = <Object?>[];
    var offersDelta = true;
    Object? next = envelope()..['cursor'] = 1000;
    // Answers given before [next], in order, as (status, body).
    final queued = <(int, String)>[];
    final h = harness(
      MockClient((request) async {
        if (request.method == 'GET') {
          final info = jsonDecode(discovery) as Map<String, dynamic>;
          if (offersDelta) {
            (info['read_state_snapshot'] as Map<String, dynamic>)['delta'] = 1;
          }
          return http.Response(jsonEncode(info), 200);
        }
        posts.add((jsonDecode(request.body) as List).single);
        if (queued.isNotEmpty) {
          final (status, body) = queued.removeAt(0);
          return http.Response(body, status);
        }
        return http.Response(jsonEncode(next), 200);
      }),
    );
    Map<String, dynamic> deltaEnvelope({int? cursor = 2000}) => {
      'read_state_snapshot': 1,
      'delta': true,
      'community_id': _community,
      'pubkey': keys.public,
      'cursor': ?cursor,
      'events': [event(coordinate: 'read-state:peer')],
    };

    final full = await h.session.fetchReadStateSnapshot();
    expect(full.delta, isFalse);
    expect(full.cursor?.value, 1000);
    expect(posts.last, isNot(contains('received_after')));

    next = deltaEnvelope();
    final delta = await h.session.fetchReadStateSnapshot(after: full.cursor);
    expect(delta.delta, isTrue);
    expect(delta.cursor?.value, 2000);
    expect(delta.events.single.id, event(coordinate: 'read-state:peer')['id']);
    expect((posts.last as Map)['received_after'], 1000);

    // A delta envelope that claims completeness or lacks a cursor is refused.
    for (final bad in [
      deltaEnvelope()..['complete'] = true,
      deltaEnvelope(cursor: null),
      deltaEnvelope()..remove('delta'),
      envelope(),
    ]) {
      next = bad;
      await expectLater(
        h.session.fetchReadStateSnapshot(after: delta.cursor),
        throwsFormatException,
      );
    }

    // Mid-deploy, a relay that predates deltas refuses the cursor; the read
    // is retried once as a newly signed full query.
    const oldRelay =
        'read_state_snapshot requires one exact version-1 own-author '
        'kind-30078 filter';
    final before = posts.length;
    queued.add((400, oldRelay));
    next = envelope()..['cursor'] = 2500;
    var completeQueries = 0;
    final retried = await h.session.fetchReadStateSnapshot(
      after: delta.cursor,
      onCompleteQuery: () => completeQueries++,
    );
    expect(retried.delta, isFalse);
    // The fallback is reported as a complete query, so a caller whose read
    // fails knows to drop its cursor.
    expect(completeQueries, 1);
    expect(retried.cursor?.value, 2500);
    expect(
      [
        for (final post in posts.skip(before))
          (post as Map).containsKey('received_after'),
      ],
      [true, false],
    );
    // A second 400, any other status, or a 400 to a full read still fails.
    for (final (after, refusals) in [
      (delta.cursor, [(400, oldRelay), (400, oldRelay)]),
      (delta.cursor, [(503, 'unavailable')]),
      (null, [(400, oldRelay)]),
    ]) {
      queued.addAll(refusals);
      await expectLater(
        h.session.fetchReadStateSnapshot(after: after),
        throwsA(isA<RelayQueryException>()),
      );
      expect(queued, isEmpty);
    }

    // A cursor from another scope, or a relay without deltas, reads it all.
    next = envelope()..['cursor'] = 3000;
    final cursor = delta.cursor!;
    for (final other in [
      (
        origin: 'https://other.example',
        viewer: cursor.viewer,
        community: cursor.community,
        value: cursor.value,
      ),
      (
        origin: cursor.origin,
        viewer: 'b' * 64,
        community: cursor.community,
        value: cursor.value,
      ),
      (
        origin: cursor.origin,
        viewer: cursor.viewer,
        community: 'fedcfedc-eeee-abcd-abcd-abcdefabcdef',
        value: cursor.value,
      ),
    ]) {
      final read = await h.session.fetchReadStateSnapshot(after: other);
      expect(read.delta, isFalse);
      expect(posts.last, isNot(contains('received_after')));
    }
    offersDelta = false;
    final read = await h.session.fetchReadStateSnapshot(after: cursor);
    expect(read.delta, isFalse);
    expect(posts.last, isNot(contains('received_after')));
  });

  for (final entry in <String, Object?>{
    'absent': {},
    'wrong version': {
      'read_state_snapshot': {'version': 2, 'community_id': _community},
    },
    'invalid community': {
      'read_state_snapshot': {'version': 1, 'community_id': 'not-uuid'},
    },
    'non object': [],
  }.entries) {
    test('rejects ${entry.key} discovery before POST', () async {
      var calls = 0;
      final h = harness(
        MockClient((_) async {
          calls++;
          return http.Response(jsonEncode(entry.value), 200);
        }),
      );
      await expectLater(
        h.session.fetchReadStateSnapshot(),
        throwsFormatException,
      );
      expect(calls, 1);
    });
  }

  test('permits valid epoch-zero timestamps', () async {
    final h = harness(responseClient(envelope(events: [event(createdAt: 0)])));
    expect(
      (await h.session.fetchReadStateSnapshot()).events.single.createdAt,
      0,
    );
  });

  final invalidEnvelopes = <String, Object? Function()>{
    'ordinary array': () => [],
    'false completeness': () => envelope()..['complete'] = false,
    'missing completeness': () => envelope()..remove('complete'),
    'wrong version': () => envelope()..['read_state_snapshot'] = 2,
    'other identity': () => envelope()..['pubkey'] = 'b' * 64,
    'other community': () =>
        envelope()..['community_id'] = 'fedcfedc-eeee-abcd-abcd-abcdefabcdef',
    'invalid snapshot id': () => envelope()..['snapshot_id'] = 'A' * 64,
    'delta flag on a complete read': () => envelope()..['delta'] = true,
    'non-integer cursor': () => envelope()..['cursor'] = '1',
    'negative cursor': () => envelope()..['cursor'] = -1,
    'invalid event': () => envelope(events: [{}]),
    'non object event': () => envelope(events: [null]),
    'wrong kind': () => envelope(events: [event(kind: 1)]),
    'wrong author': () => envelope(events: [event()..['pubkey'] = 'b' * 64]),
    'invalid signature': () => envelope(events: [event()..['sig'] = '0' * 128]),
    'canonical id mismatch': () =>
        envelope(events: [event()..['content'] = 'tampered']),
    'negative timestamp': () =>
        envelope(events: [event()..['created_at'] = -1]),
    'malformed tags': () => envelope(
      events: [
        event()
          ..['tags'] = [
            ['d', 1],
          ],
      ],
    ),
    'duplicate coordinate': () => envelope(events: [event(), event()]),
    'conflicting coordinate': () => envelope(
      events: [
        event(),
        jsonDecode(
          nostr.Event.from(
            kind: 30078,
            content: 'other version',
            createdAt: 1800000001,
            tags: [
              ['d', 'read-state:device'],
            ],
            secretKey: keys.secret,
          ).toJson(),
        ),
      ],
    ),
    'event count overflow': () => envelope(events: List.filled(4097, {})),
    'event array byte overflow': () =>
        envelope(events: [event()..['content'] = 'x' * _maxBytes]),
  };
  for (final entry in invalidEnvelopes.entries) {
    test('rejects ${entry.key} atomically and reports it', () async {
      final reporter = _RecordingDiagnostics();
      final h = _Harness(
        keys.nsec,
        responseClient(entry.value()),
        diagnostics: reporter,
      );
      await expectLater(
        h.session.fetchReadStateSnapshot(),
        throwsFormatException,
      );
      expect(reporter.operations, [DiagnosticOperation.relayQuery]);
    });
  }

  for (final stage in ['GET', 'POST']) {
    test('$stage carries hosted auth alongside snapshot proof', () async {
      final auth = _SnapshotAuth();
      final session = RelaySessionNotifier(
        httpClient: MockClient((request) async {
          if (request.method == stage &&
              request.headers['Nostr-Federated-Identity'] != 'assertion') {
            return http.Response('Hosted auth required', 401);
          }
          if (request.method == 'POST') {
            expect(request.headers['Authorization'], startsWith('Nostr '));
          }
          return http.Response(
            request.method == 'GET' ? discovery : jsonEncode(envelope()),
            200,
          );
        }),
      );
      _container(session, _Config(keys.nsec), auth: auth);
      expect((await session.fetchReadStateSnapshot()).events, hasLength(1));
    });

    for (final retirement in ['dispose', 'context change', 'timeout']) {
      test('$stage cannot send after $retirement during hosted auth', () async {
        final entered = Completer<void>();
        final release = Completer<void>();
        var authCalls = 0;
        final auth = _SnapshotAuth(
          beforeHeaders: () async {
            authCalls++;
            if (authCalls == (stage == 'GET' ? 1 : 2)) {
              entered.complete();
              await release.future;
            }
          },
        );
        final sent = <String>[];
        final session = RelaySessionNotifier(
          httpClient: MockClient((request) async {
            sent.add(request.method);
            return http.Response(
              request.method == 'GET' ? discovery : jsonEncode(envelope()),
              200,
            );
          }),
        );
        final config = _Config(keys.nsec);
        _container(session, config, auth: auth);
        final result = expectLater(
          session.fetchReadStateSnapshot(
            timeout: retirement == 'timeout'
                ? const Duration(milliseconds: 100)
                : const Duration(seconds: 5),
          ),
          retirement == 'timeout'
              ? throwsA(isA<TimeoutException>())
              : throwsStateError,
        );
        await entered.future;
        switch (retirement) {
          case 'dispose':
            session.debugDispose();
          case 'context change':
            config.change(keys.nsec, 'https://other.example');
            await Future<void>.delayed(Duration.zero);
          case 'timeout':
            await result;
        }
        release.complete();
        await result;
        // Let late auth completion reach the transport after a timeout.
        await Future<void>.delayed(Duration.zero);
        expect(sent, stage == 'GET' ? isEmpty : ['GET']);
      });
    }
    for (final status in [302, 400, 403, 413, 503]) {
      test('$stage $status is failure, never empty success', () async {
        final h = harness(
          MockClient(
            (r) async => http.Response(
              r.method == stage ? '{}' : discovery,
              r.method == stage ? status : 200,
            ),
          ),
        );
        await expectLater(
          h.session.fetchReadStateSnapshot(),
          throwsA(isA<RelayException>()),
        );
      });
    }
    test('$stage malformed UTF-8 fails closed', () async {
      final h = harness(
        MockClient(
          (r) async => r.method == stage
              ? http.Response.bytes([0xff], 200)
              : http.Response(discovery, 200),
        ),
      );
      await expectLater(
        h.session.fetchReadStateSnapshot(),
        throwsFormatException,
      );
    });
    test(
      '$stage stream is canceled at byte bound before end of body',
      () async {
        var canceled = false;
        final stream = StreamController<List<int>>(
          onCancel: () {
            canceled = true;
          },
        );
        final limit = stage == 'GET' ? 64 * 1024 : _maxBytes + 4096;
        final h = harness(
          _StreamClient((r) async {
            if (r.method != stage) {
              return http.StreamedResponse(
                Stream.value(utf8.encode(discovery)),
                200,
              );
            }
            scheduleMicrotask(() {
              stream.add(List.filled(limit, 32));
              stream.add([32]);
            });
            return http.StreamedResponse(stream.stream, 200);
          }),
        );
        await expectLater(
          h.session.fetchReadStateSnapshot(),
          throwsFormatException,
        );
        expect(canceled, isTrue);
        await stream.close();
      },
    );
    test('$stage response cannot escape disposed context', () async {
      final response = Completer<http.Response>();
      final entered = Completer<void>();
      final h = harness(
        MockClient((r) async {
          if (r.method != stage) return http.Response(discovery, 200);
          entered.complete();
          return response.future;
        }),
      );
      final result = expectLater(
        h.session.fetchReadStateSnapshot(),
        throwsStateError,
      );
      await entered.future;
      h.session.debugDispose();
      response.complete(
        http.Response(stage == 'GET' ? discovery : jsonEncode(envelope()), 200),
      );
      await result;
    });
  }

  test(
    'identity/community change during discovery forbids subsequent POST',
    () async {
      final pending = Completer<http.Response>();
      var calls = 0;
      final h = harness(
        MockClient((_) {
          calls++;
          return pending.future;
        }),
      );
      final result = expectLater(
        h.session.fetchReadStateSnapshot(),
        throwsStateError,
      );
      await Future<void>.delayed(Duration.zero);
      h.config.change(keys.nsec, 'https://other.example');
      pending.complete(http.Response(discovery, 200));
      await result;
      expect(calls, 1);
    },
  );

  test(
    'whole response timeout cancels stalled body and rotates owned client',
    () async {
      var canceled = false;
      final stalled = StreamController<List<int>>(
        onCancel: () {
          canceled = true;
        },
      );
      var created = 0;
      final clients = <_StreamClient>[];
      final config = _Config(keys.nsec);
      final session = RelaySessionNotifier(
        httpClientFactory: () {
          final index = created++;
          final client = _StreamClient(
            (r) async => http.StreamedResponse(
              index == 0
                  ? stalled.stream
                  : Stream.value(
                      utf8.encode(
                        r.method == 'GET'
                            ? discovery
                            : jsonEncode(envelope(events: [])),
                      ),
                    ),
              200,
            ),
          );
          clients.add(client);
          return client;
        },
      );
      _container(session, config);
      await expectLater(
        session.fetchReadStateSnapshot(
          timeout: const Duration(milliseconds: 20),
        ),
        throwsA(isA<TimeoutException>()),
      );
      expect(canceled, isTrue);
      expect(clients.first.closed, isTrue);
      expect((await session.fetchReadStateSnapshot()).events, isEmpty);
      expect(created, 2);
      await stalled.close();
    },
  );

  test(
    'a rate-limited snapshot holds the next request until the gate opens',
    () {
      fakeAsync((async) {
        var posts = 0;
        var limited = true;
        final session = RelaySessionNotifier(
          httpClient: MockClient((request) async {
            if (request.method == 'GET') return http.Response(discovery, 200);
            posts++;
            if (limited) {
              limited = false;
              return http.Response(
                jsonEncode({'error': 'rate-limited: slow down, retry in 60s'}),
                429,
              );
            }
            return http.Response(jsonEncode(envelope()), 200);
          }),
        );
        _container(session, _Config(keys.nsec));
        async.flushMicrotasks();

        Object? firstError;
        session.fetchReadStateSnapshot().then<void>(
          (_) {},
          onError: (Object error) => firstError = error,
        );
        async.flushMicrotasks();
        expect(firstError, isA<RelayException>());
        expect(posts, 1);

        // Decoding runs on another isolate, so only the send time is checked.
        session.fetchReadStateSnapshot().ignore();
        async.elapse(const Duration(seconds: 59));
        expect(posts, 1);
        async.elapse(const Duration(seconds: 2));
        expect(posts, 2);
      });
    },
  );

  test(
    'a snapshot paused by the rate-limit gate signs after the wait',
    () async {
      late RelaySessionNotifier session;
      var gets = 0;
      var limited = true;
      int? limitedAt;
      final postSignedAt = <int>[];
      session = RelaySessionNotifier(
        httpClient: MockClient((request) async {
          if (request.method == 'GET') {
            // While this snapshot's discovery is in flight, another snapshot's
            // POST trips the rate-limit gate.
            if (++gets == 1) {
              await expectLater(
                session.fetchReadStateSnapshot(),
                throwsA(isA<RelayException>()),
              );
            }
            return http.Response(discovery, 200);
          }
          if (limited) {
            limited = false;
            limitedAt = DateTime.now().millisecondsSinceEpoch ~/ 1000;
            return http.Response(
              jsonEncode({'error': 'rate-limited: slow down, retry in 2s'}),
              429,
            );
          }
          final auth = request.headers['Authorization']!;
          final event =
              jsonDecode(utf8.decode(base64.decode(auth.substring(6))))
                  as Map<String, dynamic>;
          postSignedAt.add(event['created_at'] as int);
          return http.Response(jsonEncode(envelope()), 200);
        }),
      );
      _container(session, _Config(keys.nsec));
      await pumpEventQueue();

      await session.fetchReadStateSnapshot();

      // Signed after the two-second pause, not before it.
      expect(postSignedAt, hasLength(1));
      expect(postSignedAt.single, greaterThanOrEqualTo(limitedAt! + 2));
    },
  );
}

class _Harness {
  final RelaySessionNotifier session;
  final _Config config;
  _Harness(String nsec, http.Client client, {DiagnosticReporter? diagnostics})
    : session = RelaySessionNotifier(httpClient: client),
      config = _Config(nsec) {
    _container(session, config, diagnostics: diagnostics);
  }
}

class _RecordingDiagnostics extends NoopDiagnosticReporter {
  final operations = <DiagnosticOperation>[];

  @override
  void reportError(
    Object error,
    StackTrace? stackTrace, {
    required DiagnosticOperation operation,
  }) => operations.add(operation);
}

void _container(
  RelaySessionNotifier session,
  _Config config, {
  HostedRelayAuth? auth,
  DiagnosticReporter? diagnostics,
}) {
  final container = ProviderContainer(
    overrides: [
      if (diagnostics != null)
        diagnosticReporterProvider.overrideWithValue(diagnostics),
      authProvider.overrideWith(_PendingAuth.new),
      if (auth != null) hostedRelayAuthProvider.overrideWithValue(auth),
      relayConfigProvider.overrideWith(() => config),
      relaySessionProvider.overrideWith(() => session),
    ],
  );
  addTearDown(container.dispose);
  container.read(relaySessionProvider);
}

class _Config extends RelayConfigNotifier {
  final String nsec;
  _Config(this.nsec);
  @override
  RelayConfig build() =>
      RelayConfig(baseUrl: 'https://relay.example/base', nsec: nsec);
  void change(String nsec, String origin) =>
      state = RelayConfig(baseUrl: origin, nsec: nsec);
}

class _PendingAuth extends AuthNotifier {
  @override
  Future<AuthState> build() => Completer<AuthState>().future;
}

class _StreamClient extends http.BaseClient {
  final Future<http.StreamedResponse> Function(http.BaseRequest) handler;
  bool closed = false;
  _StreamClient(this.handler);
  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) =>
      handler(request);
  @override
  void close() {
    closed = true;
  }
}

class _SnapshotAuth extends HostedRelayAuth {
  _SnapshotAuth({this.beforeHeaders}) : super(BuilderlabAccountClient()) {
    addTearDown(() {
      dispose();
      account.dispose();
    });
  }
  final Future<void> Function()? beforeHeaders;

  @override
  bool protects(RelayConfig config) => true;

  @override
  Future<Map<String, String>> headers(
    RelayConfig config, {
    bool background = false,
    bool fresh = false,
  }) async {
    await beforeHeaders?.call();
    return {'Nostr-Federated-Identity': 'assertion'};
  }
}
