import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart' as http_testing;
import 'package:nostr/nostr.dart' as nostr;
import 'package:pointycastle/digests/sha256.dart';
import 'package:buzz/features/age_gate/age_signal_provider.dart';
import 'package:buzz/features/channels/agent_activity/observer_subscription.dart';
import 'package:buzz/features/channels/agent_activity/observer_models.dart';
import 'package:buzz/shared/auth/auth_provider.dart';
import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/huddle/huddle.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/relay/relay_query_response.dart';

void main() {
  test(
    'Huddle commands use signed HTTP while the relay socket is paused',
    () async {
      final keys = nostr.Keys.generate();
      final grant = {
        'url': 'wss://media.example',
        'token': 'test-token',
        'room': 'scoped-room',
        'admission': 'seat',
        'identity': '${keys.public}:seat',
        'deadline': 1800000000,
      };
      final requests = <http.Request>[];
      var fail = false;
      var denied = false;
      final socketReady = Completer<_ControlledRelaySocket>();
      final sockets = <_ControlledRelaySocket>[];
      final session = RelaySessionNotifier(
        httpClient: http_testing.MockClient((request) async {
          requests.add(request);
          if (fail) throw http.ClientException('reply lost');
          if (denied) {
            return http.Response('{"error":{"code":"denied"}}', 403);
          }
          final command = jsonDecode(request.body) as Map<String, dynamic>;
          return http.Response(
            jsonEncode({
              if (command['op'] == 'join') 'grant': grant,
              if (command['op'] == 'renew') 'deadline': 1800000060,
              if (command['op'] == 'side_rooms')
                'grants': [
                  {...grant, 'room': 'scoped-room:agent:agent-admission'},
                ],
            }),
            200,
          );
        }),
        socketFactory:
            ({
              required wsUrl,
              required nsec,
              required onMessage,
              required onConnected,
              required onDisconnected,
            }) {
              final socket = _ControlledRelaySocket(
                wsUrl: wsUrl,
                nsec: nsec,
                onMessage: onMessage,
                onConnected: onConnected,
                onDisconnected: onDisconnected,
              );
              sockets.add(socket);
              if (!socketReady.isCompleted) socketReady.complete(socket);
              return socket;
            },
      );
      final container = ProviderContainer(
        overrides: [
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: keys.nsec,
            ),
          ),
          relaySessionProvider.overrideWith(() => session),
          authProvider.overrideWith(() => _AuthenticatedAuthNotifier()),
        ],
      );
      addTearDown(container.dispose);
      await container.read(authProvider.future);
      container.read(relaySessionProvider);
      final socket = await socketReady.future;
      socket.connectSuccessfully();
      session.debugPauseNow();

      final admission = container.read(huddleAdmissionProvider);
      final parameters = HuddleConnectionParameters(
        relayWebSocketUrl: 'wss://relay.example',
        nsec: keys.nsec,
        parentChannelId: 'parent',
        ephemeralChannelId: _channelId,
      );
      final main = await admission.join(parameters);
      expect(main.room, 'scoped-room');
      expect(main.deadline.millisecondsSinceEpoch, 1800000000000);
      expect(
        (await admission.renew(parameters, main)).millisecondsSinceEpoch,
        1800000060000,
      );
      final sides = await admission.sideRooms(parameters, main);
      expect(sides.single.identity, main.identity);
      expect(sides.single.room, 'scoped-room:agent:agent-admission');
      await admission.leave(parameters, main);
      expect(requests.map((request) => jsonDecode(request.body)), [
        {'op': 'join', 'parent_channel_id': 'parent'},
        {'op': 'renew', 'admission': 'seat'},
        {'op': 'side_rooms', 'admission': 'seat'},
        {'op': 'leave', 'admission': 'seat'},
      ]);

      final proofIds = <String>{};
      for (final request in requests) {
        expect(request.method, 'POST');
        expect(
          request.url.toString(),
          'https://relay.example/huddle/$_channelId',
        );
        expect(request.followRedirects, isFalse);
        final auth = request.headers['Authorization']!;
        expect(auth, startsWith('Nostr '));
        final proof = NostrEvent.fromJson(
          jsonDecode(utf8.decode(base64.decode(auth.substring(6))))
              as Map<String, dynamic>,
        );
        final payloadHash = SHA256Digest()
            .process(request.bodyBytes)
            .map((byte) => byte.toRadixString(16).padLeft(2, '0'))
            .join();
        expect(proof.kind, 27235);
        expect(proof.pubkey, keys.public);
        expect(
          proof.tags,
          containsAll([
            ['u', request.url.toString()],
            ['method', 'POST'],
            ['payload', payloadHash],
          ]),
        );
        expect(proofIds.add(proof.id), isTrue);
      }

      denied = true;
      await expectLater(
        admission.renew(parameters, main),
        throwsA(
          isA<HuddleAdmissionException>()
              .having(
                (error) => error.message,
                'message',
                'Huddle access denied.',
              )
              .having((error) => error.retryAfter, 'retryAfter', isNull),
        ),
      );
      fail = true;
      await expectLater(
        admission.join(parameters),
        throwsA(isA<http.ClientException>()),
      );
      await expectLater(
        admission.join(
          HuddleConnectionParameters(
            relayWebSocketUrl: 'wss://another.example',
            nsec: keys.nsec,
            parentChannelId: 'parent',
            ephemeralChannelId: _channelId,
          ),
        ),
        throwsStateError,
      );
      expect(requests, hasLength(6));
      expect(sockets, hasLength(1));
      expect(session.state.status, SessionStatus.disconnected);
      expect(
        sockets.single.sent.where((frame) => frame.first == 'EVENT'),
        isEmpty,
      );
    },
  );

  test(
    'confirmed minor tears down retained relay and observer providers',
    () async {
      final age = _MutableAgeNotifier();
      final sockets = <_ControlledRelaySocket>[];
      final keychain = nostr.Keys.generate();
      var httpCalls = 0;
      final pendingResponse = Completer<http.Response>();
      final session = RelaySessionNotifier(
        httpClient: http_testing.MockClient((_) {
          httpCalls++;
          return pendingResponse.future;
        }),
        socketFactory:
            ({
              required wsUrl,
              required nsec,
              required onMessage,
              required onConnected,
              required onDisconnected,
            }) {
              final socket = _ControlledRelaySocket(
                wsUrl: wsUrl,
                nsec: nsec,
                onMessage: onMessage,
                onConnected: onConnected,
                onDisconnected: onDisconnected,
              );
              sockets.add(socket);
              return socket;
            },
      );
      final container = ProviderContainer(
        overrides: [
          ageSignalProvider.overrideWith(() => age),
          relaySessionProvider.overrideWith(() => session),
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: keychain.nsec,
            ),
          ),
          authProvider.overrideWith(() => _AuthenticatedAuthNotifier()),
        ],
      );
      addTearDown(container.dispose);
      await container.read(authProvider.future);
      // Keep both providers watched even after restriction, as retained caches do.
      final relayListener = container.listen(relaySessionProvider, (_, _) {});
      final observerListener = container.listen(
        observerRelayProvider,
        (_, _) {},
      );
      addTearDown(relayListener.close);
      addTearDown(observerListener.close);
      await Future<void>.delayed(Duration.zero);
      expect(sockets, hasLength(1));
      sockets.single.connectSuccessfully();
      await Future<void>.delayed(Duration.zero);
      expect(
        container.read(relaySessionProvider).status,
        SessionStatus.connected,
      );
      expect(
        container.read(observerRelayProvider).connection,
        isNot(ObserverConnectionState.idle),
      );

      final pendingQuery = session.queryRelay(const [
        NostrFilter(kinds: [1]),
      ]);
      final retiredQuery = expectLater(pendingQuery, throwsStateError);
      await Future<void>.delayed(Duration.zero);
      expect(httpCalls, 1);
      age.setState(AgeSignalState.restricted);
      await Future<void>.delayed(Duration.zero);
      expect(sockets.single.disposeCalls, 1);
      expect(
        container.read(relaySessionProvider).status,
        SessionStatus.disconnected,
      );
      expect(
        container.read(observerRelayProvider).connection,
        ObserverConnectionState.idle,
      );
      await expectLater(
        session.queryRelay(const [
          NostrFilter(kinds: [1]),
        ]),
        throwsStateError,
      );
      expect(httpCalls, 1);
      pendingResponse.complete(http.Response('[]', 200));
      await retiredQuery;
      await session.reconnect();
      session.onAppResumed();
      sockets.first.disconnectWith(Exception('late old-socket callback'));
      await Future<void>.delayed(Duration.zero);
      expect(sockets, hasLength(1));
      expect(
        container.read(relaySessionProvider).status,
        SessionStatus.disconnected,
      );

      age.setState(AgeSignalState.allowed);
      await Future<void>.delayed(Duration.zero);
      expect(sockets, hasLength(2));
      final reconnectQuery = session.queryRelay(const [
        NostrFilter(kinds: [1]),
      ]);
      await session.reconnect();
      expect(await reconnectQuery, isEmpty);
      expect(httpCalls, 2);
      session.debugDispose();
      await expectLater(
        session.queryRelay(const [
          NostrFilter(kinds: [1]),
        ]),
        throwsStateError,
      );
      expect(httpCalls, 2);
    },
  );

  test('queryRelay sends NIP-98 auth over POST /query', () async {
    final keychain = nostr.Keys.generate();
    final nsec = keychain.nsec;
    http.Request? capturedRequest;
    final client = http_testing.MockClient((request) async {
      capturedRequest = request;
      return http.Response('[]', 200);
    });
    final session = RelaySessionNotifier(httpClient: client);
    final container = ProviderContainer(
      overrides: [
        authProvider.overrideWith(() => _PendingAuthNotifier()),
        relaySessionProvider.overrideWith(() => session),
        relayConfigProvider.overrideWith(
          () => _FakeRelayConfigNotifier(
            baseUrl: 'https://relay.example/base',
            nsec: nsec,
          ),
        ),
      ],
    );
    addTearDown(container.dispose);

    const filter = NostrFilter(
      kinds: EventKind.channelTimelineContentKinds,
      tags: {
        '#h': [_channelId],
      },
      limit: 50,
      extensions: {
        'top_level': true,
        'include_summaries': true,
        'include_aux': true,
      },
    );

    await container.read(relaySessionProvider.notifier).queryRelay([filter]);

    expect(capturedRequest, isNotNull);
    expect(capturedRequest!.method, 'POST');
    expect(capturedRequest!.url.toString(), 'https://relay.example/query');
    expect(capturedRequest!.headers['Content-Type'], 'application/json');
    expect(jsonDecode(capturedRequest!.body), [filter.toJson()]);

    final authHeader = capturedRequest!.headers['Authorization'];
    expect(authHeader, isNotNull);
    expect(authHeader, startsWith('Nostr '));
    final encoded = authHeader!.substring('Nostr '.length);
    final decoded = utf8.decode(base64Url.decode(base64Url.normalize(encoded)));
    final authEvent = jsonDecode(decoded) as Map<String, dynamic>;
    final tags = (authEvent['tags'] as List<dynamic>)
        .map((tag) => (tag as List<dynamic>).cast<String>())
        .toList();
    final payloadHash = SHA256Digest()
        .process(utf8.encode(capturedRequest!.body))
        .map((byte) => byte.toRadixString(16).padLeft(2, '0'))
        .join();

    expect(authEvent['kind'], 27235);
    expect(authEvent['pubkey'], keychain.public);
    expect(
      tags,
      anyElement(equals(<String>['u', 'https://relay.example/query'])),
    );
    expect(tags, anyElement(equals(<String>['method', 'POST'])));
    expect(tags, anyElement(equals(<String>['payload', payloadHash])));
    expect(tags.any((tag) => tag.length == 2 && tag[0] == 'nonce'), isTrue);
  });

  test('queryRelay rejects malformed event arrays', () async {
    final keychain = nostr.Keys.generate();
    final session = RelaySessionNotifier(
      httpClient: http_testing.MockClient(
        (_) async => http.Response('[{}]', 200),
      ),
    );
    final container = ProviderContainer(
      overrides: [
        authProvider.overrideWith(() => _PendingAuthNotifier()),
        relaySessionProvider.overrideWith(() => session),
        relayConfigProvider.overrideWith(
          () => _FakeRelayConfigNotifier(
            baseUrl: 'https://relay.example',
            nsec: keychain.nsec,
          ),
        ),
      ],
    );
    addTearDown(container.dispose);

    await expectLater(
      container.read(relaySessionProvider.notifier).queryRelay(const []),
      throwsA(isA<FormatException>()),
    );
  });

  test('queryRelay rotates the client after a timeout', () async {
    final clients = <_ControlledHttpClient>[];
    final session = RelaySessionNotifier(
      httpClientFactory: () {
        final client = _ControlledHttpClient();
        clients.add(client);
        return client;
      },
    );
    final container = ProviderContainer(
      overrides: [
        authProvider.overrideWith(() => _PendingAuthNotifier()),
        relaySessionProvider.overrideWith(() => session),
        relayConfigProvider.overrideWith(
          () => _FakeRelayConfigNotifier(
            baseUrl: 'https://relay.example',
            nsec: nostr.Keys.generate().nsec,
          ),
        ),
      ],
    );
    addTearDown(container.dispose);
    container.read(relaySessionProvider);

    await expectLater(
      session.queryRelay(const [], timeout: Duration.zero),
      throwsA(isA<TimeoutException>()),
    );
    expect(clients.single.closed, isTrue);

    final nextQuery = session.queryRelay(const []);
    expect(clients, hasLength(2));
    clients.last.complete(http.Response('[]', 200));

    expect(await nextQuery, isEmpty);
    expect(clients.last.closed, isFalse);
  });

  test(
    'queryRelay defers closing a timed-out client until peer queries finish',
    () async {
      final clients = <_QueuedControlledHttpClient>[];
      final session = RelaySessionNotifier(
        httpClientFactory: () {
          final client = _QueuedControlledHttpClient();
          clients.add(client);
          return client;
        },
      );
      final container = ProviderContainer(
        overrides: [
          authProvider.overrideWith(() => _PendingAuthNotifier()),
          relaySessionProvider.overrideWith(() => session),
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: nostr.Keys.generate().nsec,
            ),
          ),
        ],
      );
      addTearDown(container.dispose);
      container.read(relaySessionProvider);
      await Future<void>.delayed(Duration.zero);

      final timedOutQuery = session.queryRelay(
        const [],
        timeout: const Duration(milliseconds: 10),
      );
      final peerQuery = session.queryRelay(const []);
      expect(clients.single.requestCount, 2);

      await expectLater(timedOutQuery, throwsA(isA<TimeoutException>()));
      expect(clients.single.closed, isFalse);

      final nextQuery = session.queryRelay(const []);
      expect(clients, hasLength(2));
      clients.first.complete(1, http.Response('[]', 200));
      expect(await peerQuery, isEmpty);
      expect(clients.first.closed, isTrue);

      clients.last.complete(0, http.Response('[]', 200));
      expect(await nextQuery, isEmpty);
      expect(clients.last.closed, isFalse);
    },
  );

  test('queryRelay arms the rate-limit gate from a 429 retry hint', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    const body = '{"error":"rate-limited: quota exceeded; retry in 4s"}';
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async => http.Response(body, 429)),
    );
    addTearDown(harness.container.dispose);

    await expectLater(
      harness.session.queryRelay(const []),
      throwsA(
        isA<RelayException>()
            .having((error) => error.statusCode, 'statusCode', 429)
            .having((error) => error.body, 'body', body),
      ),
    );

    expect(gateTimers.single.duration, const Duration(seconds: 4));
    expect(gate.isActive, isTrue);
  });

  test('queryRelay uses the default gate for a 503 without a hint', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    const body = '{"error":"rate-limited: shared admission unavailable"}';
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async => http.Response(body, 503)),
    );
    addTearDown(harness.container.dispose);

    await expectLater(
      harness.session.queryRelay(const []),
      throwsA(
        isA<RelayException>()
            .having((error) => error.statusCode, 'statusCode', 503)
            .having((error) => error.body, 'body', body),
      ),
    );

    expect(gateTimers.single.duration, const Duration(seconds: 10));
    expect(gate.isActive, isTrue);
  });

  test('queryRelay does not arm the gate for a non-rate-limit error', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    const body = '{"error":"not found"}';
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async => http.Response(body, 404)),
    );
    addTearDown(harness.container.dispose);

    await expectLater(
      harness.session.queryRelay(const []),
      throwsA(
        isA<RelayException>()
            .having((error) => error.statusCode, 'statusCode', 404)
            .having((error) => error.body, 'body', body),
      ),
    );

    expect(gateTimers, isEmpty);
    expect(gate.isActive, isFalse);
  });

  test('queryRelay preserves an error with an unrecognized body', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    const body = 'upstream unavailable';
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async => http.Response(body, 503)),
    );
    addTearDown(harness.container.dispose);

    await expectLater(
      harness.session.queryRelay(const []),
      throwsA(
        isA<RelayException>()
            .having((error) => error.statusCode, 'statusCode', 503)
            .having((error) => error.body, 'body', body),
      ),
    );

    expect(gateTimers, isEmpty);
    expect(gate.isActive, isFalse);
  });

  test('queryRelay success does not arm the rate-limit gate', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async => http.Response('[]', 200)),
    );
    addTearDown(harness.container.dispose);

    expect(await harness.session.queryRelay(const []), isEmpty);
    expect(gateTimers, isEmpty);
    expect(gate.isActive, isFalse);
  });

  test('queryRelay does not wait for an active rate-limit gate', () async {
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: _ManualTimer.new,
    );
    var requestCount = 0;
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async {
        requestCount++;
        return http.Response('[]', 200);
      }),
    );
    addTearDown(harness.container.dispose);
    // Let the provider's build/dispose churn settle before arming: reading the
    // notifier registers `ref.onDispose(_dispose)`, and `_dispose` resets the
    // shared gate. Arming before that settles leaves the gate disarmed by the
    // time the request runs, which makes this row pass for the wrong reason.
    await pumpEventQueue();
    gate.activate(4);
    expect(gate.isActive, isTrue);

    final query = harness.session.queryRelay(const []);
    await Future<void>.delayed(Duration.zero);

    expect(requestCount, 1);
    expect(await query, isEmpty);
    // Still armed: the read must neither wait on the gate nor clear it.
    expect(gate.isActive, isTrue);
  });

  test(
    'history timeout rejects instead of returning partial empty data',
    () async {
      final session = RelaySessionNotifier();

      await expectLater(
        session.fetchHistory(
          const NostrFilter(kinds: [39002]),
          timeout: const Duration(milliseconds: 1),
        ),
        throwsA(isA<TimeoutException>()),
      );
    },
  );

  group('queryRelay response decoding', () {
    final eventJson = {
      'id': 'a' * 64,
      'pubkey': 'b' * 64,
      'created_at': 1700000000,
      'kind': 9,
      'tags': [
        ['h', 'channel-1'],
        ['p', 'c' * 64],
      ],
      'content': 'café \u{1F41D} 日本語',
      'sig': 'd' * 128,
    };

    http.Response json(String body, {int status = 200}) => http.Response.bytes(
      utf8.encode(body),
      status,
      headers: {'content-type': 'application/json'},
    );

    Future<void> expectFormat(
      String body,
      Object message, {
      int status = 200,
    }) async {
      final harness = _queryHarness(
        client: http_testing.MockClient(
          (_) async => json(body, status: status),
        ),
      );
      addTearDown(harness.container.dispose);
      await expectLater(
        harness.session.queryRelay(const []),
        throwsA(isA<FormatException>().having((e) => e.message, 'm', message)),
      );
    }

    test('parses events and keeps non-ASCII content intact', () async {
      final harness = _queryHarness(
        client: http_testing.MockClient(
          (_) async => json(jsonEncode([eventJson, eventJson])),
        ),
      );
      addTearDown(harness.container.dispose);

      final events = await harness.session.queryRelay(const []);

      expect(events, hasLength(2));
      expect(events.first.toJson(), eventJson);
    });

    test('profile search decodes through the same path', () async {
      final profile = {...eventJson, 'kind': 0};
      final harness = _queryHarness(
        client: http_testing.MockClient(
          (_) async => json(jsonEncode([profile, eventJson])),
        ),
      );
      addTearDown(harness.container.dispose);

      final events = await harness.session.searchProfiles('wes');

      expect(events.map((e) => e.kind), [0]);
    });

    test('requests gzip and inflates a compressed success body', () async {
      String? acceptEncoding;
      final harness = _queryHarness(
        client: http_testing.MockClient((request) async {
          acceptEncoding = request.headers['Accept-Encoding'];
          return http.Response.bytes(
            gzip.encode(utf8.encode(jsonEncode([eventJson]))),
            200,
            headers: {
              'content-type': 'application/json',
              'content-encoding': 'gzip',
            },
          );
        }),
      );
      addTearDown(harness.container.dispose);

      final events = await harness.session.queryRelay(const []);

      expect(acceptEncoding, 'gzip');
      expect(events.single.toJson(), eventJson);
    });

    test(
      'inflates a compressed error body for the gate and exception',
      () async {
        final gateTimers = <_ManualTimer>[];
        final gate = RelayRateLimitGate(
          now: () => DateTime(2026),
          timerFactory: (duration, callback) {
            final timer = _ManualTimer(duration, callback);
            gateTimers.add(timer);
            return timer;
          },
        );
        const body = '{"error":"rate-limited: quota exceeded; retry in 7s"}';
        final harness = _queryHarness(
          gate: gate,
          client: http_testing.MockClient(
            (_) async => http.Response.bytes(
              gzip.encode(utf8.encode(body)),
              429,
              headers: {
                'content-type': 'application/json',
                'content-encoding': 'gzip',
              },
            ),
          ),
        );
        addTearDown(harness.container.dispose);

        await expectLater(
          harness.session.queryRelay(const []),
          throwsA(
            isA<RelayException>()
                .having((e) => e.statusCode, 'statusCode', 429)
                .having((e) => e.body, 'body', body),
          ),
        );
        expect(gateTimers.single.duration, const Duration(seconds: 7));
      },
    );

    test('malformed JSON surfaces the parser FormatException', () async {
      await expectFormat('{"oops"', isNot(startsWith('relay returned')));
    });

    test('a non-list response is rejected', () async {
      await expectFormat(
        '{"events":[]}',
        'relay returned malformed query response',
      );
    });

    test('a non-object element is rejected', () async {
      await expectFormat('[1]', 'relay returned malformed query event');
    });

    test('a malformed event names the field error', () async {
      await expectFormat(
        '[{}]',
        startsWith('relay returned malformed query event: '),
      );
    });

    test('invalid UTF-8 is a FormatException', () async {
      final harness = _queryHarness(
        client: http_testing.MockClient(
          (_) async => http.Response.bytes(
            [0x5b, 0xff, 0x5d],
            200,
            headers: {'content-type': 'application/json'},
          ),
        ),
      );
      addTearDown(harness.container.dispose);
      await expectLater(
        harness.session.queryRelay(const []),
        throwsA(isA<FormatException>()),
      );
    });

    test('a body that fails to decode is reported', () async {
      final reporter = _RecordingDiagnostics();
      final harness = _queryHarness(
        client: http_testing.MockClient((_) async => json('{"oops"')),
        diagnostics: reporter,
      );
      addTearDown(harness.container.dispose);

      await expectLater(
        harness.session.queryRelay(const []),
        throwsA(isA<FormatException>()),
      );
      expect(reporter.errors, [
        (FormatException, DiagnosticOperation.relayQuery),
      ]);
    });

    test('an error status keeps its body and skips decoding', () async {
      var decodes = 0;
      const body = '{"error":"nope"}';
      final harness = _queryHarness(
        client: http_testing.MockClient((_) async => json(body, status: 500)),
        queryDecoder: (response) {
          decodes++;
          return decodeRelayQueryResponse(response);
        },
      );
      addTearDown(harness.container.dispose);

      await expectLater(
        harness.session.queryRelay(const []),
        throwsA(
          isA<RelayException>()
              .having((e) => e.statusCode, 'statusCode', 500)
              .having((e) => e.body, 'body', body),
        ),
      );
      expect(decodes, 0);
    });

    test('a session disposed during decoding discards the events', () async {
      final decoder = _GatedDecoder();
      final harness = _queryHarness(
        client: http_testing.MockClient(
          (_) async => json(jsonEncode([eventJson])),
        ),
        queryDecoder: decoder.call,
      );
      addTearDown(harness.container.dispose);

      final query = harness.session.queryRelay(const []);
      final outcome = expectLater(query, throwsStateError);
      await decoder.started.future;
      harness.session.debugDispose();
      decoder.gate.complete();

      await outcome;
    });

    test('a retired session reports retirement, not a decode error', () async {
      final reporter = _RecordingDiagnostics();
      final decoder = _GatedDecoder();
      final harness = _queryHarness(
        client: http_testing.MockClient((_) async => json('{"oops"')),
        queryDecoder: decoder.call,
        diagnostics: reporter,
      );
      addTearDown(harness.container.dispose);

      final query = harness.session.queryRelay(const []);
      final outcome = expectLater(query, throwsStateError);
      await decoder.started.future;
      harness.session.debugDispose();
      decoder.gate.complete();

      await outcome;
      expect(reporter.errors, isEmpty);
    });

    test('an age restriction during decoding discards the events', () async {
      final age = _MutableAgeNotifier();
      final decoder = _GatedDecoder();
      final harness = _queryHarness(
        client: http_testing.MockClient(
          (_) async => json(jsonEncode([eventJson])),
        ),
        queryDecoder: decoder.call,
        age: age,
      );
      addTearDown(harness.container.dispose);
      final listener = harness.container.listen(
        relaySessionProvider,
        (_, _) {},
      );
      addTearDown(listener.close);

      final query = harness.session.queryRelay(const []);
      final outcome = expectLater(query, throwsStateError);
      await decoder.started.future;
      age.setState(AgeSignalState.restricted);
      await Future<void>.delayed(Duration.zero);
      decoder.gate.complete();

      await outcome;
    });

    test('a session retired before decoding never decodes', () async {
      final response = Completer<http.Response>();
      final decoder = _GatedDecoder();
      final harness = _queryHarness(
        client: http_testing.MockClient((_) => response.future),
        queryDecoder: decoder.call,
      );
      addTearDown(harness.container.dispose);

      final query = harness.session.queryRelay(const []);
      final outcome = expectLater(query, throwsStateError);
      await Future<void>.delayed(Duration.zero);
      harness.session.debugDispose();
      response.complete(json(jsonEncode([eventJson])));

      await outcome;
      expect(decoder.calls, 0);
    });
  });

  group('searchProfiles', () {
    Map<String, dynamic> profileJson(int kind, String name) => {
      'id': name.padRight(64, '0'),
      'pubkey': 'a' * 64,
      'created_at': 1,
      'kind': kind,
      'tags': <List<String>>[],
      'content': jsonEncode({'name': name}),
      'sig': 'b' * 128,
    };

    ({
      ProviderContainer container,
      List<http.Request> requests,
      void Function(Duration) advance,
    })
    harness(http.Response Function(http.Request request) respond) {
      final requests = <http.Request>[];
      var now = DateTime(2026);
      final session = RelaySessionNotifier(
        httpClient: http_testing.MockClient((request) async {
          requests.add(request);
          return respond(request);
        }),
        now: () => now,
      );
      final container = ProviderContainer(
        overrides: [
          authProvider.overrideWith(() => _PendingAuthNotifier()),
          relaySessionProvider.overrideWith(() => session),
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: nostr.Keys.generate().nsec,
            ),
          ),
        ],
      );
      addTearDown(container.dispose);
      return (
        container: container,
        requests: requests,
        advance: (duration) => now = now.add(duration),
      );
    }

    test('posts the name query to /profiles/search with NIP-98 auth', () async {
      final h = harness(
        (_) => http.Response(
          jsonEncode([
            profileJson(0, 'wes'),
            profileJson(1, 'note'),
            // A person with no kind:0 is found by their verified head.
            profileJson(30382, 'head'),
          ]),
          200,
        ),
      );

      final events = await h.container
          .read(relaySessionProvider.notifier)
          .searchProfiles('  wes ', limit: 8);

      expect(events.map((event) => event.kind), [0, 30382]);
      expect(h.requests, hasLength(1));
      final request = h.requests.single;
      expect(request.method, 'POST');
      expect(request.url.toString(), 'https://relay.example/profiles/search');
      expect(jsonDecode(request.body), {'query': 'wes', 'limit': 8});
      final auth = request.headers['Authorization']!;
      final authEvent =
          jsonDecode(
                utf8.decode(
                  base64Url.decode(
                    base64Url.normalize(auth.substring('Nostr '.length)),
                  ),
                ),
              )
              as Map<String, dynamic>;
      expect(
        authEvent['tags'],
        anyElement(equals(['u', 'https://relay.example/profiles/search'])),
      );
    });

    test(
      'falls back to NIP-50 on 404 and retries the endpoint later',
      () async {
        final h = harness(
          (request) => request.url.path == '/profiles/search'
              ? http.Response('not found', 404)
              : http.Response(jsonEncode([profileJson(0, 'wes')]), 200),
        );
        final session = h.container.read(relaySessionProvider.notifier);

        final events = await session.searchProfiles('wes', limit: 8);
        expect(events.map((event) => event.content), [
          jsonEncode({'name': 'wes'}),
        ]);
        expect(h.requests.map((request) => request.url.path), [
          '/profiles/search',
          '/query',
        ]);
        expect(jsonDecode(h.requests.last.body), [
          NostrFilters.searchUsers('wes', limit: 8).toJson(),
        ]);

        // Inside the retry window the relay is known to lack the endpoint.
        h.requests.clear();
        h.advance(
          RelaySessionNotifier.profileSearchRetry - const Duration(seconds: 1),
        );
        await session.searchProfiles('wes', limit: 8);
        expect(h.requests.map((request) => request.url.path), ['/query']);

        h.requests.clear();
        h.advance(const Duration(seconds: 1));
        await session.searchProfiles('wes', limit: 8);
        expect(h.requests.map((request) => request.url.path), [
          '/profiles/search',
          '/query',
        ]);
      },
    );

    test('falls back to NIP-50 on 405', () async {
      final h = harness(
        (request) => request.url.path == '/profiles/search'
            ? http.Response('', 405)
            : http.Response('[]', 200),
      );

      await h.container
          .read(relaySessionProvider.notifier)
          .searchProfiles('wes');

      expect(h.requests.map((request) => request.url.path), [
        '/profiles/search',
        '/query',
      ]);
    });

    test('surfaces other endpoint errors without a fallback', () async {
      final h = harness((_) => http.Response('{"error":"boom"}', 500));

      await expectLater(
        h.container.read(relaySessionProvider.notifier).searchProfiles('wes'),
        throwsA(
          isA<RelayException>().having(
            (error) => error.statusCode,
            'statusCode',
            500,
          ),
        ),
      );
      expect(h.requests.map((request) => request.url.path), [
        '/profiles/search',
      ]);
    });

    test('uses NIP-50 for a limit the endpoint does not accept', () async {
      final h = harness((_) => http.Response('[]', 200));

      await h.container
          .read(relaySessionProvider.notifier)
          .searchProfiles('wes', limit: 101);

      expect(h.requests.map((request) => request.url.path), ['/query']);
    });
  });

  test('background disconnect rejects in-flight history', () async {
    final session = RelaySessionNotifier();
    final container = ProviderContainer(
      overrides: [relaySessionProvider.overrideWith(() => session)],
    );
    addTearDown(container.dispose);
    container.read(relaySessionProvider);

    final history = session.fetchHistory(
      const NostrFilter(kinds: [39002]),
      timeout: const Duration(seconds: 1),
    );
    final expectation = expectLater(history, throwsException);

    session.debugPauseNow();

    await expectation;
  });

  test('retries a dropped connected session without live subscriptions', () {
    final session = RelaySessionNotifier();
    final container = ProviderContainer(
      overrides: [relaySessionProvider.overrideWith(() => session)],
    );
    addTearDown(container.dispose);
    container.read(relaySessionProvider);

    session.debugHandleConnected();
    session.debugHandleDisconnected();

    expect(session.state.status, SessionStatus.reconnecting);
    expect(session.state.reconnectAttempt, 1);
  });

  test('classifies relay internal auth errors as transient', () {
    expect(
      classifyRelayAuthFailure(
        'error: internal error checking restriction state',
      ),
      isNot(isA<RelayAuthRejectedException>()),
    );
    expect(
      classifyRelayAuthFailure('restricted: access revoked'),
      isA<RelayAuthRejectedException>(),
    );
  });

  test(
    'stops reconnecting without deleting community after auth rejection',
    () async {
      final session = RelaySessionNotifier();
      final auth = _FakeAuthNotifier();
      final container = ProviderContainer(
        overrides: [
          relaySessionProvider.overrideWith(() => session),
          authProvider.overrideWith(() => auth),
        ],
      );
      addTearDown(container.dispose);
      container.read(relaySessionProvider);

      session.debugHandleDisconnected(
        const RelayAuthRejectedException('auth-required: verification failed'),
      );
      await Future<void>.delayed(Duration.zero);

      expect(session.state.status, SessionStatus.disconnected);
    },
  );

  test('ignores callbacks from a socket replaced by a config change', () async {
    final sockets = <_ControlledRelaySocket>[];
    final keychain = nostr.Keys.generate();
    final session = RelaySessionNotifier(
      socketFactory:
          ({
            required wsUrl,
            required nsec,
            required onMessage,
            required onConnected,
            required onDisconnected,
          }) {
            final socket = _ControlledRelaySocket(
              wsUrl: wsUrl,
              nsec: nsec,
              onMessage: onMessage,
              onConnected: onConnected,
              onDisconnected: onDisconnected,
            );
            sockets.add(socket);
            return socket;
          },
    );
    final config = _FakeRelayConfigNotifier(
      baseUrl: 'https://old.example',
      nsec: keychain.nsec,
    );
    final container = ProviderContainer(
      overrides: [
        relaySessionProvider.overrideWith(() => session),
        relayConfigProvider.overrideWith(() => config),
        authProvider.overrideWith(() => _AuthenticatedAuthNotifier()),
      ],
    );
    addTearDown(container.dispose);
    await container.read(authProvider.future);
    final subscription = container.listen(relaySessionProvider, (_, _) {});
    addTearDown(subscription.close);
    await Future<void>.delayed(Duration.zero);

    config.update(baseUrl: 'https://new.example', nsec: keychain.nsec);
    await Future<void>.delayed(Duration.zero);
    expect(sockets, hasLength(2));

    sockets.first.disconnectWith(
      const RelayAuthRejectedException('blocked: stale community'),
    );
    sockets.first.connectSuccessfully();
    expect(session.state.status, SessionStatus.connecting);

    sockets.last.connectSuccessfully();
    expect(session.state.status, SessionStatus.connected);
  });

  test(
    'auth reloads keep the socket until status or identity changes',
    () async {
      final sockets = <_ControlledRelaySocket>[];
      final keychain = nostr.Keys.generate();
      final auth = _ReloadingAuthNotifier()..pubkey = keychain.public;
      final session = RelaySessionNotifier(
        socketFactory:
            ({
              required wsUrl,
              required nsec,
              required onMessage,
              required onConnected,
              required onDisconnected,
            }) {
              final socket = _ControlledRelaySocket(
                wsUrl: wsUrl,
                nsec: nsec,
                onMessage: onMessage,
                onConnected: onConnected,
                onDisconnected: onDisconnected,
              );
              sockets.add(socket);
              return socket;
            },
      );
      final container = ProviderContainer(
        overrides: [
          relaySessionProvider.overrideWith(() => session),
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: keychain.nsec,
            ),
          ),
          authProvider.overrideWith(() => auth),
        ],
      );
      addTearDown(container.dispose);
      await container.read(authProvider.future);
      final listener = container.listen(relaySessionProvider, (_, _) {});
      addTearDown(listener.close);
      await Future<void>.delayed(Duration.zero);
      sockets.single.connectSuccessfully();

      final events = <NostrEvent>[];
      final subscribed = session.subscribe(_channelFilter, events.add);
      await Future<void>.delayed(Duration.zero);
      final subId = sockets.single.sent.single[1];
      session.debugHandleSocketMessageForTest(['EOSE', subId]);
      await subscribed;

      // An invite join reloads auth twice for the same signed-in identity.
      for (var i = 0; i < 2; i++) {
        container.invalidate(authProvider);
        await container.read(authProvider.future);
        await Future<void>.delayed(Duration.zero);
      }

      expect(sockets, hasLength(1));
      expect(sockets.single.disposeCalls, 0);
      expect(session.state.status, SessionStatus.connected);
      session.debugHandleSocketMessageForTest([
        'EVENT',
        subId,
        _event().toJson(),
      ]);
      session.debugFlushEventBuffer();
      expect(events.map((event) => event.id), ['event-1']);

      auth.pubkey = nostr.Keys.generate().public;
      container.invalidate(authProvider);
      await container.read(authProvider.future);
      await Future<void>.delayed(Duration.zero);
      expect(sockets, hasLength(2));
      expect(sockets.first.disposeCalls, 1);

      auth.status = AuthStatus.unauthenticated;
      container.invalidate(authProvider);
      await container.read(authProvider.future);
      await Future<void>.delayed(Duration.zero);
      expect(sockets, hasLength(2));
      expect(sockets.last.disposeCalls, 1);
    },
  );

  test('does not schedule reconnects after background disconnect', () {
    final session = RelaySessionNotifier();
    final container = ProviderContainer(
      overrides: [relaySessionProvider.overrideWith(() => session)],
    );
    addTearDown(container.dispose);
    container.read(relaySessionProvider);

    session.debugHandleConnected();
    session.debugPauseNow();
    session.debugHandleDisconnected();

    expect(session.state.status, SessionStatus.disconnected);
  });

  test(
    'resume reconnects a stale session and holds requests until AUTH',
    () async {
      final sockets = <_ControlledRelaySocket>[];
      final keychain = nostr.Keys.generate();
      var now = DateTime(2026, 8, 2, 12);
      final session = RelaySessionNotifier(
        now: () => now,
        socketFactory:
            ({
              required wsUrl,
              required nsec,
              required onMessage,
              required onConnected,
              required onDisconnected,
            }) {
              final socket = _ControlledRelaySocket(
                wsUrl: wsUrl,
                nsec: nsec,
                onMessage: onMessage,
                onConnected: onConnected,
                onDisconnected: onDisconnected,
              );
              sockets.add(socket);
              return socket;
            },
      );
      final container = ProviderContainer(
        overrides: [
          relaySessionProvider.overrideWith(() => session),
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: keychain.nsec,
            ),
          ),
          authProvider.overrideWith(() => _AuthenticatedAuthNotifier()),
        ],
      );
      addTearDown(container.dispose);
      await container.read(authProvider.future);
      final subscription = container.listen(relaySessionProvider, (_, _) {});
      addTearDown(subscription.close);
      await Future<void>.delayed(Duration.zero);
      sockets.single.connectSuccessfully();

      session.onAppPaused();
      now = now.add(const Duration(minutes: 5));
      session.onAppResumed();
      await Future<void>.delayed(Duration.zero);

      expect(sockets, hasLength(2));
      expect(sockets.first.disposeCalls, 1);
      expect(session.state.status, SessionStatus.reconnecting);

      // The relay rejects a REQ sent before AUTH, so the session holds it.
      final history = session.fetchHistory(
        NostrFilter(kinds: const [0], authors: [keychain.public]),
      );
      unawaited(session.subscribe(NostrFilter(kinds: const [9]), (_) {}));
      await Future<void>.delayed(Duration.zero);
      expect(sockets.last.sent, isEmpty);
      sockets.last.connectSuccessfully();
      final reqs = sockets.last.sent;
      expect(reqs.map((message) => message.first), ['REQ', 'REQ']);
      final historyReq = reqs.singleWhere(
        (message) => (message[2] as Map)['kinds'].contains(0),
      );
      session.debugHandleSocketMessageForTest(['EOSE', historyReq[1]]);
      expect(await history, isEmpty);
    },
  );

  test(
    'resume keeps a connected session within the background grace period',
    () async {
      final sockets = <_ControlledRelaySocket>[];
      final keychain = nostr.Keys.generate();
      var now = DateTime(2026, 8, 2, 12);
      final session = RelaySessionNotifier(
        now: () => now,
        socketFactory:
            ({
              required wsUrl,
              required nsec,
              required onMessage,
              required onConnected,
              required onDisconnected,
            }) {
              final socket = _ControlledRelaySocket(
                wsUrl: wsUrl,
                nsec: nsec,
                onMessage: onMessage,
                onConnected: onConnected,
                onDisconnected: onDisconnected,
              );
              sockets.add(socket);
              return socket;
            },
      );
      final container = ProviderContainer(
        overrides: [
          relaySessionProvider.overrideWith(() => session),
          relayConfigProvider.overrideWith(
            () => _FakeRelayConfigNotifier(
              baseUrl: 'https://relay.example',
              nsec: keychain.nsec,
            ),
          ),
          authProvider.overrideWith(() => _AuthenticatedAuthNotifier()),
        ],
      );
      addTearDown(container.dispose);
      await container.read(authProvider.future);
      final subscription = container.listen(relaySessionProvider, (_, _) {});
      addTearDown(subscription.close);
      await Future<void>.delayed(Duration.zero);
      sockets.single.connectSuccessfully();

      session.onAppPaused();
      now = now.add(const Duration(seconds: 4));
      session.onAppResumed();
      await Future<void>.delayed(Duration.zero);

      expect(sockets, hasLength(1));
      expect(sockets.single.disposeCalls, 0);
      expect(session.state.status, SessionStatus.connected);
    },
  );

  test(
    'a subscriber that throws is reported and the rest of its batch still arrives',
    () async {
      final reporter = _RecordingDiagnostics();
      final delivered = <String>[];
      final flush = await _batchWithThrowingSubscriber(reporter, delivered);

      flush();

      expect(delivered, ['event-2']);
      expect(reporter.errors, [
        (StateError, DiagnosticOperation.eventSubscriber),
      ]);
    },
  );

  test(
    'with no destination, a throwing subscriber surfaces as uncaught and the batch still arrives',
    () async {
      final delivered = <String>[];
      final flush = await _batchWithThrowingSubscriber(
        const NoopDiagnosticReporter(),
        delivered,
      );
      final uncaught = <Object>[];

      runZonedGuarded(flush, (error, _) => uncaught.add(error));

      expect(delivered, ['event-2']);
      expect(uncaught, [isA<StateError>()]);
    },
  );

  test('delivers the same live event to each matching subscription', () async {
    final session = RelaySessionNotifier();
    final firstEvents = <NostrEvent>[];
    final secondEvents = <NostrEvent>[];
    const filter = NostrFilter(
      kinds: EventKind.channelEventKinds,
      tags: {
        '#h': [_channelId],
      },
      limit: 50,
    );

    final firstSubscribe = session.subscribe(filter, firstEvents.add);
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribeFirst = await firstSubscribe;

    final secondSubscribe = session.subscribe(filter, secondEvents.add);
    session.debugHandleMessage(['EOSE', 'l-2']);
    final unsubscribeSecond = await secondSubscribe;

    final event = _event();
    session.debugHandleMessage(['EVENT', 'l-1', event.toJson()]);
    session.debugHandleMessage(['EVENT', 'l-2', event.toJson()]);
    session.debugFlushEventBuffer();

    expect(firstEvents.map((event) => event.id), [event.id]);
    expect(secondEvents.map((event) => event.id), [event.id]);

    session.debugHandleMessage(['EVENT', 'l-1', event.toJson()]);
    session.debugFlushEventBuffer();

    expect(firstEvents.map((event) => event.id), [event.id]);
    expect(secondEvents.map((event) => event.id), [event.id]);

    unsubscribeFirst();
    unsubscribeSecond();
  });

  test('a live event observer sees each delivery, and a throw in it costs '
      'the subscriber nothing', () async {
    final session = RelaySessionNotifier();
    final delivered = <String>[];
    final observed = <String>[];
    var throwing = true;
    final removeFirst = session.addLiveEventObserver((event) {
      if (throwing) throw StateError('observer bug');
    });
    final remove = session.addLiveEventObserver((event) {
      observed.add(event.id);
    });

    final subscribe = session.subscribe(
      _channelFilter,
      (event) => delivered.add(event.id),
    );
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    final uncaught = <Object>[];
    runZonedGuarded(() {
      session.debugHandleMessage([
        'EVENT',
        'l-1',
        _event(id: 'event-1').toJson(),
      ]);
      session.debugFlushEventBuffer();
    }, (error, _) => uncaught.add(error));

    expect(uncaught, [isA<StateError>()]);
    expect(delivered, ['event-1']);
    expect(observed, ['event-1']);

    removeFirst();
    remove();
    throwing = false;
    session.debugHandleMessage([
      'EVENT',
      'l-1',
      _event(id: 'event-2').toJson(),
    ]);
    session.debugFlushEventBuffer();

    expect(delivered, ['event-1', 'event-2']);
    expect(observed, ['event-1']);
    unsubscribe();
  });

  test('flushes replay events before a post-EOSE query can begin', () async {
    final session = RelaySessionNotifier();
    final deliveryPhases = <bool>[];
    var queryHasBegun = false;
    const filter = NostrFilter(
      kinds: EventKind.channelEventKinds,
      tags: {
        '#h': [_channelId],
      },
      limit: 50,
    );

    final subscribe = session.subscribe(
      filter,
      (_) => deliveryPhases.add(queryHasBegun),
    );
    final replayEvent = _event();
    session.debugHandleMessage(['EVENT', 'l-1', replayEvent.toJson()]);
    session.debugHandleMessage(['EOSE', 'l-1']);

    final unsubscribe = await subscribe;
    queryHasBegun = true;
    // The original batch timer must not deliver the replay event after the
    // caller has advanced to its query phase.
    session.debugFlushEventBuffer();

    expect(deliveryPhases, [false]);
    unsubscribe();
  });

  test('terminal CLOSED fails a live subscribe before ready', () async {
    final session = RelaySessionNotifier();
    const filter = NostrFilter(kinds: [EventKind.agentObserverFrame], limit: 0);

    final subscribe = session.subscribe(filter, (_) {});
    session.debugHandleMessage([
      'CLOSED',
      'l-1',
      'restricted: p-gated events require #p matching your pubkey',
    ]);

    await expectLater(
      subscribe,
      throwsA(
        isA<Exception>().having(
          (error) => error.toString(),
          'message',
          contains('p-gated events require #p'),
        ),
      ),
    );
  });

  test(
    'retryable CLOSED before EOSE retains and retries the live sub',
    () async {
      final timers = <_ManualTimer>[];
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier(
        retryTimerFactory: (duration, callback) {
          final timer = _ManualTimer(duration, callback);
          timers.add(timer);
          return timer;
        },
      );
      session.debugAttachSocketForTest(socket);

      final subscribe = session.subscribe(_channelFilter, (_) {});
      session.debugHandleMessage(['CLOSED', 'l-1', 'error: relay overloaded']);
      final unsubscribe = await subscribe;

      expect(timers.single.duration, const Duration(seconds: 1));
      timers.single.fire();
      await Future<void>.delayed(Duration.zero);

      expect(_reqs(socket).where((req) => req[1] == 'l-1'), hasLength(2));
      unsubscribe();
    },
  );

  test('retryable CLOSED reports retrying until replay is ready', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final deliveredEvents = <NostrEvent>[];
    final statuses = <RelaySubscriptionStatus>[];
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);

    final subscribe = session.subscribeWithStatus(
      _channelFilter,
      deliveredEvents.add,
      onStatusChanged: (status) {
        if (status == RelaySubscriptionStatus.ready) {
          expect(deliveredEvents, hasLength(statuses.isEmpty ? 0 : 1));
        }
        statuses.add(status);
      },
    );
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;
    expect(statuses, [RelaySubscriptionStatus.ready]);

    session.debugHandleMessage(['CLOSED', 'l-1', 'error: relay overloaded']);
    expect(statuses, [
      RelaySubscriptionStatus.ready,
      RelaySubscriptionStatus.retrying,
    ]);

    timers.single.fire();
    await Future<void>.delayed(Duration.zero);
    session.debugHandleMessage([
      'EVENT',
      'l-1',
      _event(createdAt: 30).toJson(),
    ]);
    expect(statuses, [
      RelaySubscriptionStatus.ready,
      RelaySubscriptionStatus.retrying,
    ]);

    session.debugHandleMessage(['EOSE', 'l-1']);
    expect(statuses, [
      RelaySubscriptionStatus.ready,
      RelaySubscriptionStatus.retrying,
      RelaySubscriptionStatus.ready,
    ]);
    unsubscribe();
  });

  test('CLOSED retries back off and reset after EOSE', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 1));
    timers.last.fire();
    await Future<void>.delayed(Duration.zero);
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 2));

    session.debugHandleMessage(['EOSE', 'l-1']);
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 1));
    unsubscribe();
  });

  test('CLOSED retry backoff saturates before a high-attempt shift', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    for (var attempt = 0; attempt < 100; attempt++) {
      session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
      expect(
        timers.last.duration,
        attempt >= 5
            ? const Duration(seconds: 30)
            : Duration(seconds: 1 << attempt),
      );
      timers.last.fire();
      await Future<void>.delayed(Duration.zero);
    }

    unsubscribe();
  });

  test('CLOSED retries reset after a delivered event', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    timers.last.fire();
    await Future<void>.delayed(Duration.zero);
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 2));

    session.debugHandleMessage([
      'EVENT',
      'l-1',
      _event(createdAt: 30).toJson(),
    ]);
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 1));
    unsubscribe();
  });

  test('CLOSED retries reset after disconnect and reconnect', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    timers.last.fire();
    await Future<void>.delayed(Duration.zero);
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 2));

    session.debugResetClosedRetriesForDisconnect();
    expect(timers.last.isActive, isFalse);
    session.debugSetSessionStatus(SessionStatus.connected);
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    expect(timers.last.duration, const Duration(seconds: 1));
    unsubscribe();
  });

  test('a CLOSED retry timer does not send while disconnected', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;
    final requestCount = _reqs(socket).length;

    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    session.debugSetSessionStatus(SessionStatus.reconnecting);
    timers.single.fire();
    await Future<void>.delayed(Duration.zero);

    expect(_reqs(socket), hasLength(requestCount));
    unsubscribe();
  });

  test('terminal CLOSED removes a live sub without retrying it', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    await subscribe;

    session.debugHandleMessage(['CLOSED', 'l-1', 'restricted: access revoked']);
    await session.debugReplayLiveSubscriptions();

    expect(timers, isEmpty);
    expect(_reqs(socket).where((req) => req[1] == 'l-1'), hasLength(1));
  });

  test('a deadline CLOSED retries a live sub but fails history', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final statuses = <RelaySubscriptionStatus>[];
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribeWithStatus(
      _channelFilter,
      (_) {},
      onStatusChanged: statuses.add,
    );
    session.debugHandleMessage(['EOSE', 'l-1']);
    await subscribe;

    session.debugHandleMessage(['CLOSED', 'l-1', 'error: query timed out']);
    expect(statuses.last, RelaySubscriptionStatus.retrying);
    timers.single.fire();
    await Future<void>.delayed(Duration.zero);
    expect(_reqs(socket).where((req) => req[1] == 'l-1'), hasLength(2));

    final history = session.fetchHistory(_channelFilter);
    final historyId = _reqs(socket).last[1] as String;
    session.debugHandleMessage(['CLOSED', historyId, 'error: query timed out']);
    await expectLater(history, throwsA(isA<Exception>()));
  });

  test('unsubscribe and dispose cancel CLOSED retry timers', () async {
    final timers = <_ManualTimer>[];
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        timers.add(timer);
        return timer;
      },
    );
    session.debugAttachSocketForTest(socket);

    final firstSubscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await firstSubscribe;
    session.debugHandleMessage(['CLOSED', 'l-1', 'error: transient']);
    final unsubscribeTimer = timers.last;
    unsubscribe();
    expect(unsubscribeTimer.isActive, isFalse);

    final secondSubscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-2']);
    await secondSubscribe;
    session.debugHandleMessage(['CLOSED', 'l-2', 'error: transient']);
    final disposeTimer = timers.last;
    session.debugDispose();
    expect(disposeTimer.isActive, isFalse);
  });

  test('rate-limited live CLOSED honours the gate floor', () async {
    final retryTimers = <_ManualTimer>[];
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    final session = RelaySessionNotifier(
      rateLimitGate: gate,
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        retryTimers.add(timer);
        return timer;
      },
    );
    final socket = _RecordingRelaySocket();
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    session.debugHandleMessage([
      'CLOSED',
      'l-1',
      'rate-limited: quota exceeded; retry in 4s',
    ]);

    expect(
      retryTimers.single.duration.inMilliseconds,
      inInclusiveRange(3990, 4000),
    );
    expect(gateTimers.single.duration, const Duration(seconds: 4));
    unsubscribe();
  });

  test('rate-limited live CLOSED honors an immediate retry hint', () async {
    final retryTimers = <_ManualTimer>[];
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    final session = RelaySessionNotifier(
      rateLimitGate: gate,
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        retryTimers.add(timer);
        return timer;
      },
    );
    final socket = _RecordingRelaySocket();
    session.debugAttachSocketForTest(socket);
    final subscribe = session.subscribe(_channelFilter, (_) {});
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;

    session.debugHandleMessage([
      'CLOSED',
      'l-1',
      'rate-limited: quota exceeded; retry in 0s',
    ]);

    expect(retryTimers.single.duration, const Duration(seconds: 1));
    expect(gateTimers, isEmpty);
    expect(gate.isActive, isFalse);
    unsubscribe();
  });

  test(
    'rate-limited CLOSED retry does not survive a superseded connection',
    () async {
      final retryTimers = <_ManualTimer>[];
      final gateTimers = <_ManualTimer>[];
      final gate = RelayRateLimitGate(
        now: () => DateTime(2026),
        timerFactory: (duration, callback) {
          final timer = _ManualTimer(duration, callback);
          gateTimers.add(timer);
          return timer;
        },
      );
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier(
        rateLimitGate: gate,
        retryTimerFactory: (duration, callback) {
          final timer = _ManualTimer(duration, callback);
          retryTimers.add(timer);
          return timer;
        },
      );
      session.debugAttachSocketForTest(socket);
      final subscribe = session.subscribe(_channelFilter, (_) {});
      session.debugHandleMessage(['EOSE', 'l-1']);
      final unsubscribe = await subscribe;
      socket.messages.clear();

      session.debugHandleMessage([
        'CLOSED',
        'l-1',
        'rate-limited: quota exceeded; retry in 4s',
      ]);
      retryTimers.single.fire();
      await Future<void>.delayed(Duration.zero);
      expect(_reqs(socket), isEmpty);

      session.debugSupersedeConnection();
      final replacementReplay = session.debugReplayLiveSubscriptions();
      await Future<void>.delayed(Duration.zero);
      gateTimers.single.fire();
      await replacementReplay;
      await Future<void>.delayed(Duration.zero);

      expect(_reqs(socket).where((req) => req[1] == 'l-1'), hasLength(1));
      unsubscribe();
    },
  );

  test('simultaneous rate-limited CLOSED retries are replay-paced', () async {
    final retryTimers = <_ManualTimer>[];
    final gateTimers = <_ManualTimer>[];
    final replayDelays = <Duration>[];
    final replayDelayCompleters = <Completer<void>>[];
    final gate = RelayRateLimitGate(
      now: () => DateTime(2026),
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      rateLimitGate: gate,
      retryTimerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        retryTimers.add(timer);
        return timer;
      },
      replayDelay: (duration) {
        replayDelays.add(duration);
        final completer = Completer<void>();
        replayDelayCompleters.add(completer);
        return completer.future;
      },
    );
    session.debugAttachSocketForTest(socket);

    for (var i = 0; i < 30; i++) {
      final subscribe = session.subscribe(
        _filterForChannel('channel-$i'),
        (_) {},
      );
      session.debugHandleMessage(['EOSE', 'l-${i + 1}']);
      await subscribe;
    }
    socket.messages.clear();

    for (var i = 0; i < 30; i++) {
      session.debugHandleMessage([
        'CLOSED',
        'l-${i + 1}',
        'rate-limited: quota exceeded; retry in 4s',
      ]);
    }
    for (final timer in retryTimers) {
      timer.fire();
    }
    await Future<void>.delayed(Duration.zero);
    expect(_reqs(socket), isEmpty);

    gateTimers.single.fire();
    await Future<void>.delayed(Duration.zero);
    expect(_reqs(socket), hasLength(8));
    expect(replayDelays, [const Duration(milliseconds: 50)]);

    for (final expectedCount in [16, 24, 30]) {
      replayDelayCompleters.last.complete();
      await Future<void>.delayed(Duration.zero);
      expect(_reqs(socket), hasLength(expectedCount));
    }
    expect(replayDelays, [
      const Duration(milliseconds: 50),
      const Duration(milliseconds: 50),
      const Duration(milliseconds: 50),
    ]);
    session.debugDispose();
  });

  test('active rate-limit gate does not delay a new live subscribe', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(rateLimitGate: gate);
    session.debugAttachSocketForTest(socket);
    gate.activate(4);

    final subscribe = session.subscribe(_channelFilter, (_) {});

    expect(_reqs(socket), hasLength(1));
    expect(gateTimers.single.duration, const Duration(seconds: 4));
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;
    unsubscribe();
    session.debugDispose();
  });

  test('gated history cannot register on a replacement relay', () async {
    final gate = RelayRateLimitGate();
    final harness = _queryHarness(
      gate: gate,
      client: http_testing.MockClient((_) async => http.Response('[]', 200)),
    );
    addTearDown(harness.container.dispose);
    gate.activate(4);
    final retired = expectLater(
      harness.session.fetchHistory(_channelFilter),
      throwsStateError,
    );
    harness.container.invalidate(relayConfigProvider);
    harness.container.read(relaySessionProvider);
    final replacement = _RecordingRelaySocket();
    harness.session.debugAttachSocketForTest(replacement);
    await retired;
    expect(_reqs(replacement), isEmpty);
  });

  test('rate-limited history CLOSED gates the next REQ', () async {
    final gateTimers = <_ManualTimer>[];
    final gate = RelayRateLimitGate(
      timerFactory: (duration, callback) {
        final timer = _ManualTimer(duration, callback);
        gateTimers.add(timer);
        return timer;
      },
    );
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(rateLimitGate: gate);
    session.debugAttachSocketForTest(socket);

    final first = session.fetchHistory(_channelFilter);
    session.debugHandleMessage([
      'CLOSED',
      'h-1',
      'rate-limited: quota exceeded; retry in 4s',
    ]);
    await expectLater(first, throwsException);

    final second = session.fetchHistory(_channelFilter);
    await Future<void>.delayed(Duration.zero);
    expect(_reqs(socket), hasLength(1));
    expect(gateTimers.single.duration, const Duration(seconds: 4));

    gateTimers.single.fire();
    await Future<void>.delayed(Duration.zero);
    expect(_reqs(socket), hasLength(2));
    session.debugHandleMessage(['EOSE', 'h-2']);
    await second;
  });

  test(
    'visible channel owners restore and ignore out-of-order release',
    () async {
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier();
      session.debugAttachSocketForTest(socket);
      const channelIds = ['channel-a', 'channel-b', 'channel-c'];

      for (var i = 0; i < channelIds.length; i++) {
        final subscribe = session.subscribe(
          _filterForChannel(channelIds[i]),
          (_) {},
        );
        session.debugHandleMessage(['EOSE', 'l-${i + 1}']);
        await subscribe;
      }

      final releaseA = session.registerVisibleChannel('channel-a');
      final releaseB = session.registerVisibleChannel('channel-b');
      final releaseC = session.registerVisibleChannel('channel-c');
      releaseB();
      socket.messages.clear();
      await session.debugReplayLiveSubscriptions();
      expect(_replayedChannelIds(socket).first, 'channel-c');

      releaseC();
      socket.messages.clear();
      await session.debugReplayLiveSubscriptions();
      expect(_replayedChannelIds(socket).first, 'channel-a');

      releaseB();
      releaseA();
    },
  );

  test('replay is visible-first and batched eight at a time', () async {
    final replayDelays = <Duration>[];
    final replayDelayCompleter = Completer<void>();
    final socket = _RecordingRelaySocket();
    final session = RelaySessionNotifier(
      replayDelay: (duration) {
        replayDelays.add(duration);
        return replayDelayCompleter.future;
      },
    );
    session.debugAttachSocketForTest(socket);

    for (var i = 0; i < 9; i++) {
      final channelId = i == 8 ? _visibleChannelId : 'channel-$i';
      final subscribe = session.subscribe(_filterForChannel(channelId), (_) {});
      session.debugHandleMessage(['EOSE', 'l-${i + 1}']);
      await subscribe;
    }
    socket.messages.clear();
    final releaseVisibleChannel = session.registerVisibleChannel(
      _visibleChannelId,
    );

    final replay = session.debugReplayLiveSubscriptions();
    await Future<void>.delayed(Duration.zero);

    final firstBatch = _reqs(socket);
    expect(firstBatch, hasLength(8));
    expect((firstBatch.first[2] as Map<String, dynamic>)['#h'], [
      _visibleChannelId,
    ]);
    expect(replayDelays, [const Duration(milliseconds: 50)]);

    replayDelayCompleter.complete();
    await replay;
    expect(_reqs(socket), hasLength(9));
    releaseVisibleChannel();
  });

  test(
    'replay generation guard bails after a connection is superseded',
    () async {
      final replayDelayCompleter = Completer<void>();
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier(
        replayDelay: (_) => replayDelayCompleter.future,
      );
      session.debugAttachSocketForTest(socket);

      for (var i = 0; i < 9; i++) {
        final subscribe = session.subscribe(
          _filterForChannel('channel-$i'),
          (_) {},
        );
        session.debugHandleMessage(['EOSE', 'l-${i + 1}']);
        await subscribe;
      }
      socket.messages.clear();

      final replay = session.debugReplayLiveSubscriptions();
      await Future<void>.delayed(Duration.zero);
      expect(_reqs(socket), hasLength(8));

      session.debugSupersedeConnection();
      replayDelayCompleter.complete();
      await replay;

      expect(_reqs(socket), hasLength(8));
    },
  );

  test('live onClosed callback runs only for a terminal CLOSED', () async {
    final session = RelaySessionNotifier();
    final closedMessages = <String>[];
    const filter = NostrFilter(kinds: [EventKind.agentObserverFrame], limit: 0);

    final subscribe = session.subscribe(
      filter,
      (_) {},
      onClosed: closedMessages.add,
    );
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;
    session.debugHandleMessage([
      'CLOSED',
      'l-1',
      'error: temporarily unavailable',
    ]);
    expect(closedMessages, isEmpty);
    session.debugHandleMessage([
      'CLOSED',
      'l-1',
      'restricted: no longer valid',
    ]);

    expect(closedMessages, ['restricted: no longer valid']);
    unsubscribe();
  });

  // The relay rejects an over-quota EVENT on the OK channel rather than with a
  // bare NOTICE, because a NOTICE carries no event id and `_pendingEvents` is
  // keyed by one — nothing settled, so the publish could only time out. The
  // gate arming that used to depend on the NOTICE has to happen here too.
  test(
    'a rate-limited OK rejection fails the publish and arms the gate',
    () async {
      final gateTimers = <_ManualTimer>[];
      final gate = RelayRateLimitGate(
        now: () => DateTime(2026),
        timerFactory: (duration, callback) {
          final timer = _ManualTimer(duration, callback);
          gateTimers.add(timer);
          return timer;
        },
      );
      final session = RelaySessionNotifier(rateLimitGate: gate);
      session.debugAttachSocketForTest(_RecordingRelaySocket());

      final publish = session.publish(_event());
      session.debugHandleMessage([
        'OK',
        'event-1',
        false,
        'rate-limited: quota exceeded; retry in 4s',
      ]);

      await expectLater(publish, throwsA(isA<Exception>()));
      expect(
        gate.isActive,
        isTrue,
        reason:
            'back-pressure now arrives on the OK channel — without arming here '
            'the client fails the send and retries into the same quota',
      );
      expect(gateTimers.single.duration, const Duration(seconds: 4));
    },
  );

  test(
    'publish waits out the rate-limit gate before timeout registration and send',
    () async {
      final gateTimers = <_ManualTimer>[];
      final gate = RelayRateLimitGate(
        now: () => DateTime(2026),
        timerFactory: (duration, callback) {
          final timer = _ManualTimer(duration, callback);
          gateTimers.add(timer);
          return timer;
        },
      );
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier(rateLimitGate: gate);
      session.debugAttachSocketForTest(socket);

      final firstPublish = session.publish(_event(id: 'event-a'));
      session.debugHandleMessage([
        'OK',
        'event-a',
        false,
        'rate-limited: quota exceeded; retry in 4s',
      ]);
      await expectLater(firstPublish, throwsA(isA<Exception>()));

      var secondSettled = false;
      final secondPublish = session.publish(
        _event(id: 'event-b'),
        timeout: Duration.zero,
      );
      unawaited(secondPublish.whenComplete(() => secondSettled = true));
      await Future<void>.delayed(Duration.zero);

      expect(
        socket.messages.where((message) => message.first == 'EVENT'),
        hasLength(1),
        reason: 'the next EVENT must remain unsent while the gate is active',
      );
      expect(
        secondSettled,
        isFalse,
        reason:
            'the publish timeout must not start until after the gate expires',
      );

      gateTimers.single.fire();
      await Future<void>.microtask(() {});

      final events = socket.messages
          .where((message) => message.first == 'EVENT')
          .toList();
      expect(events, hasLength(2));
      expect((events.last[1] as Map<String, dynamic>)['id'], 'event-b');
      session.debugHandleMessage(['OK', 'event-b', true, '']);
      expect((await secondPublish).id, 'event-b');
    },
  );

  test(
    'a gated publish is cancelled if the connection changes while waiting',
    () async {
      final gateTimers = <_ManualTimer>[];
      final gate = RelayRateLimitGate(
        now: () => DateTime(2026),
        timerFactory: (duration, callback) {
          final timer = _ManualTimer(duration, callback);
          gateTimers.add(timer);
          return timer;
        },
      );
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier(rateLimitGate: gate);
      session.debugAttachSocketForTest(socket);
      gate.activate(4);

      final publish = session.publish(_event(id: 'event-b'));
      session.debugSupersedeConnection();
      gateTimers.single.fire();

      await expectLater(publish, throwsA(isA<StateError>()));
      expect(socket.messages, isEmpty);
    },
  );

  test('an ordinary OK rejection does not arm the gate', () async {
    final gate = RelayRateLimitGate(now: () => DateTime(2026));
    final session = RelaySessionNotifier(rateLimitGate: gate);
    session.debugAttachSocketForTest(_RecordingRelaySocket());

    final publish = session.publish(_event());
    session.debugHandleMessage([
      'OK',
      'event-1',
      false,
      'invalid: bad signature',
    ]);

    await expectLater(publish, throwsA(isA<Exception>()));
    expect(
      gate.isActive,
      isFalse,
      reason: 'only `rate-limited:` rejections signal back-pressure',
    );
  });

  test('an invalid rejection is reported without the relay text', () async {
    final reporter = _RecordingDiagnostics();
    final harness = _queryHarness(
      client: http_testing.MockClient((_) async => http.Response('[]', 200)),
      diagnostics: reporter,
    );
    addTearDown(harness.container.dispose);
    final session = harness.session;
    session.debugAttachSocketForTest(_RecordingRelaySocket());

    final archived = session.publish(_event(id: 'event-1'));
    session.debugHandleMessage([
      'OK',
      'event-1',
      false,
      'invalid: channel is archived',
    ]);
    await expectLater(archived, throwsA(isA<Exception>()));
    // A read-state retry past the relay's clock window, which the app
    // recovers from.
    final stale = session.publish(_event(id: 'event-stale'));
    session.debugHandleMessage([
      'OK',
      'event-stale',
      false,
      'invalid: event timestamp too far from server time',
    ]);
    await expectLater(stale, throwsA(isA<Exception>()));
    // Ordinary outcomes of Add Members (for an agent's policy or a guest) and
    // of a sole owner's Leave.
    for (final (id, reason) in [
      ('event-policy', 'invalid: policy:nobody'),
      ('event-owner-only', 'invalid: policy:owner_only'),
      ('event-last-owner', 'invalid: cannot remove the last owner'),
      (
        'event-guest-add',
        'invalid: only members can add people in this channel',
      ),
    ]) {
      final refused = session.publish(_event(id: id));
      session.debugHandleMessage(['OK', id, false, reason]);
      await expectLater(refused, throwsA(isA<Exception>()));
    }
    expect(reporter.errors, isEmpty);

    final invalid = session.publish(_event(id: 'event-2'));
    session.debugHandleMessage([
      'OK',
      'event-2',
      false,
      'invalid: bad signature',
    ]);
    await expectLater(invalid, throwsA(isA<Exception>()));
    session.debugHandleMessage(['CLOSED', 'sub-1', 'invalid: bad filter']);
    // No pending publish, as for a typing indicator or a reply after timeout.
    session.debugHandleMessage([
      'OK',
      'event-3',
      false,
      'invalid: bad signature',
    ]);

    expect(reporter.errors, [
      (RelayInvalidRequest, DiagnosticOperation.relayRejection),
      (RelayInvalidRequest, DiagnosticOperation.relayRejection),
      (RelayInvalidRequest, DiagnosticOperation.relayRejection),
    ]);
  });

  group('errors from relay calls say which call and why', () {
    test('a rejected publish carries the call and reason class', () async {
      final session = RelaySessionNotifier();
      session.debugAttachSocketForTest(_RecordingRelaySocket());

      final publish = session.publish(_event());
      session.debugHandleMessage([
        'OK',
        'event-1',
        false,
        'rate-limited: slow down',
      ]);

      await expectLater(
        publish,
        throwsA(
          isA<RelayEventRejectedException>()
              .having((error) => error.call, 'call', RelayCall.publish)
              .having(
                (error) => error.reason,
                'reason',
                RelayReason.rateLimited,
              ),
        ),
      );
    });

    test('an escaped error keeps the stack of the call', () async {
      final session = RelaySessionNotifier();
      session.debugAttachSocketForTest(_RecordingRelaySocket());

      final publish = _publishFromTheCaller(session);
      session.debugHandleMessage(['OK', 'event-1', false, 'invalid: bad']);

      StackTrace? stack;
      try {
        await publish;
      } on RelayEventRejectedException catch (_, trace) {
        stack = trace;
      }
      expect(stack.toString(), contains('_publishFromTheCaller'));
    });

    test(
      'a publish held by the rate limit keeps the stack of its caller',
      () async {
        final gateTimers = <_ManualTimer>[];
        final gate = RelayRateLimitGate(
          timerFactory: (duration, callback) {
            final timer = _ManualTimer(duration, callback);
            gateTimers.add(timer);
            return timer;
          },
        );
        final session = RelaySessionNotifier(rateLimitGate: gate);
        session.debugAttachSocketForTest(_RecordingRelaySocket());
        gate.activate(4);

        final publish = _publishFromTheCaller(session);
        gateTimers.single.fire();
        await Future<void>.delayed(Duration.zero);
        session.debugHandleMessage(['OK', 'event-1', false, 'invalid: bad']);

        StackTrace? stack;
        try {
          await publish;
        } on RelayEventRejectedException catch (_, trace) {
          stack = trace;
        }
        expect(stack.toString(), contains('_publishFromTheCaller'));
      },
    );

    test(
      'a history request held by the rate limit keeps the stack of its caller',
      () async {
        final gateTimers = <_ManualTimer>[];
        final gate = RelayRateLimitGate(
          timerFactory: (duration, callback) {
            final timer = _ManualTimer(duration, callback);
            gateTimers.add(timer);
            return timer;
          },
        );
        final session = RelaySessionNotifier(rateLimitGate: gate);
        final socket = _RecordingRelaySocket();
        session.debugAttachSocketForTest(socket);
        gate.activate(4);

        final history = _fetchHistoryFromTheCaller(session);
        gateTimers.single.fire();
        await Future<void>.delayed(Duration.zero);
        session.debugHandleMessage([
          'CLOSED',
          _reqs(socket).last[1] as String,
          'restricted: not a member',
        ]);

        StackTrace? stack;
        try {
          await history;
        } on RelayClosedException catch (_, trace) {
          stack = trace;
        }
        expect(stack.toString(), contains('_fetchHistoryFromTheCaller'));
      },
    );

    test('a submit held by signing keeps the stack of its caller', () async {
      final session = RelaySessionNotifier();
      final socket = _RecordingRelaySocket();
      session.debugAttachSocketForTest(socket);
      final relay = SignedEventRelay(
        session: session,
        nsec: nostr.Keys.generate().nsec,
      );

      final submit = _submitFromTheCaller(relay);
      await Future<void>.delayed(Duration.zero);
      final sent = socket.messages.single;
      session.debugHandleMessage([
        'OK',
        (sent[1] as Map<String, dynamic>)['id'],
        false,
        'invalid: bad',
      ]);

      StackTrace? stack;
      try {
        await submit;
      } on RelayEventRejectedException catch (_, trace) {
        stack = trace;
      }
      expect(stack.toString(), contains('_submitFromTheCaller'));
    });

    test('an unacknowledged publish is a timeout of the publish', () async {
      final session = RelaySessionNotifier();
      session.debugAttachSocketForTest(_RecordingRelaySocket());

      await expectLater(
        session.publish(_event(), timeout: Duration.zero),
        throwsA(
          isA<RelayAckTimeoutError>()
              .having((error) => error.call, 'call', RelayCall.publish)
              .having((error) => error.duration, 'duration', Duration.zero)
              .having(
                (error) => error.toString(),
                'text',
                'TimeoutException: Event event-1 not acknowledged '
                    'within 0:00:00.000000',
              ),
        ),
      );
    });

    test('a history timeout is a timeout of the history call', () async {
      final session = RelaySessionNotifier();

      await expectLater(
        session.fetchHistory(
          const NostrFilter(kinds: [39002]),
          timeout: const Duration(milliseconds: 1),
        ),
        throwsA(
          isA<RelayTimeoutException>()
              .having((error) => error.call, 'call', RelayCall.history)
              .having((error) => error.reason, 'reason', RelayReason.timeout)
              .having(
                (error) => error.toString(),
                'text',
                'TimeoutException: Relay history request timed out after '
                    '0:00:00.001000',
              ),
        ),
      );
    });

    test('a query timeout is a timeout of the query', () async {
      final harness = _queryHarness(client: _ControlledHttpClient());
      addTearDown(harness.container.dispose);

      await expectLater(
        harness.session.queryRelay(const [], timeout: Duration.zero),
        throwsA(
          isA<RelayTimeoutException>().having(
            (error) => error.call,
            'call',
            RelayCall.query,
          ),
        ),
      );
    });

    test('a history CLOSED carries the call and the relay prefix', () async {
      final socket = _RecordingRelaySocket();
      final session = RelaySessionNotifier();
      session.debugAttachSocketForTest(socket);

      final history = session.fetchHistory(_channelFilter);
      session.debugHandleMessage([
        'CLOSED',
        _reqs(socket).last[1] as String,
        'restricted: not a member',
      ]);

      await expectLater(
        history,
        throwsA(
          isA<RelayClosedException>()
              .having((error) => error.call, 'call', RelayCall.history)
              .having((error) => error.reason, 'reason', RelayReason.restricted)
              .having(
                (error) => error.toString(),
                'text',
                'Exception: restricted: not a member',
              ),
        ),
      );
    });

    test('a live subscribe CLOSED carries the call', () async {
      final session = RelaySessionNotifier();

      final subscribe = session.subscribe(_channelFilter, (_) {});
      session.debugHandleMessage(['CLOSED', 'l-1', 'blocked: no']);

      await expectLater(
        subscribe,
        throwsA(
          isA<RelayClosedException>()
              .having((error) => error.call, 'call', RelayCall.subscribe)
              .having((error) => error.reason, 'reason', RelayReason.blocked),
        ),
      );
    });
  });
}

class _ControlledHttpClient extends http.BaseClient {
  final _response = Completer<http.StreamedResponse>();
  bool closed = false;

  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) =>
      _response.future;

  void complete(http.Response response) {
    _response.complete(
      http.StreamedResponse(
        Stream.value(response.bodyBytes),
        response.statusCode,
        headers: response.headers,
        reasonPhrase: response.reasonPhrase,
        request: response.request,
      ),
    );
  }

  @override
  void close() => closed = true;
}

class _QueuedControlledHttpClient extends http.BaseClient {
  final List<Completer<http.StreamedResponse>> _responses = [];
  bool closed = false;

  int get requestCount => _responses.length;

  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) {
    final response = Completer<http.StreamedResponse>();
    _responses.add(response);
    return response.future;
  }

  void complete(int requestIndex, http.Response response) {
    _responses[requestIndex].complete(
      http.StreamedResponse(
        Stream.value(response.bodyBytes),
        response.statusCode,
        headers: response.headers,
        reasonPhrase: response.reasonPhrase,
        request: response.request,
      ),
    );
  }

  @override
  void close() => closed = true;
}

/// Holds the production decoder until the test releases it, so a test can
/// change the session while a real decode is outstanding.
class _GatedDecoder {
  final gate = Completer<void>();
  final started = Completer<void>();
  int calls = 0;

  Future<List<NostrEvent>> call(http.Response response) async {
    calls++;
    started.complete();
    await gate.future;
    return decodeRelayQueryResponse(response);
  }
}

class _QueryHarness {
  final ProviderContainer container;
  final RelaySessionNotifier session;

  _QueryHarness({required this.container, required this.session});
}

_QueryHarness _queryHarness({
  RelayRateLimitGate? gate,
  required http.Client client,
  RelayQueryDecoder? queryDecoder,
  AgeSignalNotifier? age,
  DiagnosticReporter? diagnostics,
}) {
  final session = RelaySessionNotifier(
    httpClient: client,
    rateLimitGate: gate,
    queryDecoder: queryDecoder ?? decodeRelayQueryResponse,
  );
  final container = ProviderContainer(
    overrides: [
      if (age != null) ageSignalProvider.overrideWith(() => age),
      if (diagnostics != null)
        diagnosticReporterProvider.overrideWithValue(diagnostics),
      authProvider.overrideWith(() => _PendingAuthNotifier()),
      relaySessionProvider.overrideWith(() => session),
      relayConfigProvider.overrideWith(
        () => _FakeRelayConfigNotifier(
          baseUrl: 'https://relay.example',
          nsec: nostr.Keys.generate().nsec,
        ),
      ),
    ],
  );
  container.read(relaySessionProvider);
  return _QueryHarness(container: container, session: session);
}

class _FakeAuthNotifier extends AuthNotifier {
  @override
  Future<AuthState> build() async =>
      const AuthState(status: AuthStatus.unauthenticated);
}

class _AuthenticatedAuthNotifier extends AuthNotifier {
  @override
  Future<AuthState> build() async =>
      const AuthState(status: AuthStatus.authenticated);
}

class _ReloadingAuthNotifier extends AuthNotifier {
  AuthStatus status = AuthStatus.authenticated;
  String? pubkey;

  @override
  Future<AuthState> build() async => AuthState(
    status: status,
    community: Community(
      id: 'community-1',
      name: 'Example',
      relayUrl: 'https://relay.example',
      pubkey: pubkey,
      addedAt: DateTime(2026),
    ),
  );
}

class _ControlledRelaySocket extends RelaySocket {
  final void Function() _connected;
  final void Function(Object? error) _disconnected;
  int disposeCalls = 0;
  final sent = <List<dynamic>>[];

  _ControlledRelaySocket({
    required super.wsUrl,
    required super.nsec,
    required super.onMessage,
    required super.onConnected,
    required super.onDisconnected,
  }) : _connected = onConnected,
       _disconnected = onDisconnected;

  @override
  Future<void> connect() async {}

  @override
  void send(List<dynamic> payload) => sent.add(payload);

  @override
  void dispose() {
    disposeCalls++;
  }

  void connectSuccessfully() => _connected();

  void disconnectWith(Object? error) => _disconnected(error);
}

const _channelId = '11111111-1111-4111-8111-111111111111';

class _FakeRelayConfigNotifier extends RelayConfigNotifier {
  final String _baseUrl;
  final String? _nsec;

  _FakeRelayConfigNotifier({required String baseUrl, required String? nsec})
    : _baseUrl = baseUrl,
      _nsec = nsec;

  @override
  RelayConfig build() => RelayConfig(baseUrl: _baseUrl, nsec: _nsec);
}

Future<NostrEvent> _publishFromTheCaller(RelaySessionNotifier session) =>
    session.publish(_event());

Future<List<NostrEvent>> _fetchHistoryFromTheCaller(
  RelaySessionNotifier session,
) => session.fetchHistory(_channelFilter);

Future<NostrEvent> _submitFromTheCaller(SignedEventRelay relay) => relay.submit(
  kind: 1,
  content: '',
  tags: const [],
  onSigned: (_) => Future<void>.delayed(Duration.zero),
);

NostrEvent _event({int createdAt = 20, String id = 'event-1'}) {
  return NostrEvent(
    id: id,
    pubkey: 'alice',
    createdAt: createdAt,
    kind: EventKind.streamMessageV2,
    tags: [
      ['h', _channelId],
    ],
    content: 'hello',
    sig: 'sig',
  );
}

const _visibleChannelId = '99999999-9999-4999-8999-999999999999';
const _channelFilter = NostrFilter(
  kinds: EventKind.channelEventKinds,
  tags: {
    '#h': [_channelId],
  },
  limit: 0,
);

NostrFilter _filterForChannel(String channelId) => NostrFilter(
  kinds: EventKind.channelEventKinds,
  tags: {
    '#h': [channelId],
  },
  limit: 0,
);

List<String> _replayedChannelIds(_RecordingRelaySocket socket) => _reqs(socket)
    .map(
      (message) =>
          ((message[2] as Map<String, dynamic>)['#h'] as List).single as String,
    )
    .toList();

List<List<dynamic>> _reqs(_RecordingRelaySocket socket) =>
    socket.messages.where((message) => message.first == 'REQ').toList();

class _RecordingRelaySocket extends RelaySocket {
  _RecordingRelaySocket()
    : super(
        wsUrl: 'wss://relay.example',
        nsec: null,
        onMessage: (_) {},
        onConnected: () {},
        onDisconnected: (_) {},
      );

  final List<List<dynamic>> messages = [];

  @override
  void send(List<dynamic> payload) => messages.add(payload);

  @override
  void dispose() {}
}

class _ManualTimer implements Timer {
  _ManualTimer(this.duration, this._callback);

  final Duration duration;
  final void Function() _callback;
  bool _active = true;

  void fire() {
    if (!_active) return;
    _active = false;
    _callback();
  }

  @override
  void cancel() => _active = false;

  @override
  bool get isActive => _active;

  @override
  int get tick => _active ? 0 : 1;
}

class _MutableAgeNotifier extends AgeSignalNotifier {
  @override
  AgeSignalState build() => AgeSignalState.allowed;

  void setState(AgeSignalState value) => state = value;
}

// HTTP transport tests hold authentication steady, avoiding unrelated native
// storage initialization and provider retirement while a query is in flight.
class _PendingAuthNotifier extends AuthNotifier {
  @override
  Future<AuthState> build() => Completer<AuthState>().future;
}

class _RecordingDiagnostics extends NoopDiagnosticReporter {
  final errors = <(Type, DiagnosticOperation)>[];

  @override
  void reportError(
    Object error,
    StackTrace? stackTrace, {
    required DiagnosticOperation operation,
  }) => errors.add((error.runtimeType, operation));
}

/// Subscribes a handler that throws on `event-1` and buffers `event-1` and
/// `event-2`. Returns the flush that delivers them.
Future<void Function()> _batchWithThrowingSubscriber(
  DiagnosticReporter reporter,
  List<String> delivered,
) async {
  final sockets = <_ControlledRelaySocket>[];
  final keychain = nostr.Keys.generate();
  final auth = _ReloadingAuthNotifier()..pubkey = keychain.public;
  final session = RelaySessionNotifier(
    socketFactory:
        ({
          required wsUrl,
          required nsec,
          required onMessage,
          required onConnected,
          required onDisconnected,
        }) {
          final socket = _ControlledRelaySocket(
            wsUrl: wsUrl,
            nsec: nsec,
            onMessage: onMessage,
            onConnected: onConnected,
            onDisconnected: onDisconnected,
          );
          sockets.add(socket);
          return socket;
        },
  );
  final container = ProviderContainer(
    overrides: [
      relaySessionProvider.overrideWith(() => session),
      relayConfigProvider.overrideWith(
        () => _FakeRelayConfigNotifier(
          baseUrl: 'https://relay.example',
          nsec: keychain.nsec,
        ),
      ),
      authProvider.overrideWith(() => auth),
      diagnosticReporterProvider.overrideWithValue(reporter),
    ],
  );
  addTearDown(container.dispose);
  await container.read(authProvider.future);
  final listener = container.listen(relaySessionProvider, (_, _) {});
  addTearDown(listener.close);
  await Future<void>.delayed(Duration.zero);
  sockets.single.connectSuccessfully();

  final subscribed = session.subscribe(_channelFilter, (event) {
    if (event.id == 'event-1') throw StateError('handler bug');
    delivered.add(event.id);
  });
  await Future<void>.delayed(Duration.zero);
  final subId = sockets.single.sent.single[1];
  session.debugHandleSocketMessageForTest(['EOSE', subId]);
  await subscribed;

  for (final id in ['event-1', 'event-2']) {
    session.debugHandleSocketMessageForTest([
      'EVENT',
      subId,
      _event(id: id).toJson(),
    ]);
  }
  return session.debugFlushEventBuffer;
}
