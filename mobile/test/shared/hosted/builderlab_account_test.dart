import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/hosted/known_community_sync.dart';
import '../community/community_storage_test.dart' show FakeSecureStorage;
import 'dart:async';

import 'hosted_http_fixture.dart';

import 'dart:convert';

import 'package:buzz/shared/hosted/builderlab_account.dart';
import 'package:buzz/shared/storage/serial_queue.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final expiry = DateTime.now()
      .toUtc()
      .add(const Duration(days: 1))
      .toIso8601String();
  final verifier = List.filled(43, 'a').join();
  setUp(() => FlutterSecureStorage.setMockInitialValues({}));

  test(
    'same-subject setup completion resumes a parked account removal',
    () async {
      var needsSetup = true;
      var removals = 0;
      final client = BuilderlabAccountClient(
        storage: FakeSecureStorage(),
        httpClient: MockClient((request) async {
          if (request.url.path.endsWith('/exchange')) {
            return http.Response(
              jsonEncode({
                'session_credential': 'same-credential',
                'expires_at': expiry,
              }),
              200,
            );
          }
          if (request.url.path.endsWith('/me')) {
            return http.Response(
              jsonEncode({
                'subject': 'same-owner',
                'expires_at': expiry,
                'account_status': needsSetup
                    ? 'ACCOUNT_STATUS_NEEDS_DETAILS'
                    : 'ACCOUNT_STATUS_ACTIVE',
              }),
              200,
            );
          }
          removals++;
          return http.Response('{}', needsSetup ? 403 : 200);
        }),
      );
      await client.exchange(code: 'first', verifier: verifier);
      final sync = KnownCommunitySync(
        account: client,
        storage: FakeSecureStorage(),
        localCommunities: () async => [],
      );
      addTearDown(() {
        sync.dispose();
        client.dispose();
      });
      await sync.remove('wss://team.example');
      await sync.synchronize();
      expect(sync.failure, AccountFailure.accountSetupRequired);
      expect(removals, 1);
      await client.restore();
      await sync.synchronize();
      expect(
        removals,
        1,
        reason: 'ordinary restore must not bypass the parked session',
      );
      needsSetup = false;
      await client.exchange(code: 'setup-completed', verifier: verifier);
      await sync.synchronize();
      expect(client.account!.subject, 'same-owner');
      expect(removals, 2);
      expect(await sync.pendingRemovals('same-owner'), isEmpty);
      expect(sync.failure, isNull);
    },
  );

  test(
    'real client exchanges PKCE code, verifies, persists and restores session',
    () async {
      final requests = <http.Request>[];
      final transport = MockClient((request) async {
        requests.add(request);
        expect(request.url.origin, 'https://app.builderlab.xyz');
        expect(request.followRedirects, isFalse);
        expect(request.headers.containsKey('cookie'), isFalse);
        if (request.url.path.endsWith('/exchange')) {
          expect(jsonDecode(request.body), {
            'code': 'one-use',
            'code_verifier': verifier,
          });
          expect(
            request.headers.containsKey('X-BB-Session-Credential'),
            isFalse,
          );
          return http.Response(
            jsonEncode({'session_credential': 'secret', 'expires_at': expiry}),
            200,
          );
        }
        expect(request.headers['X-BB-Session-Credential'], 'secret');
        return http.Response(
          jsonEncode({
            'subject': 'account-1',
            'email': 'owner@example.com',
            'expires_at': expiry,
          }),
          200,
        );
      });
      // The notification extension's copy follows every adopt and clear.
      final shared = <String?>[];
      var unshareFails = false;
      var shareFails = true;
      Future<void> share(String? credential) async {
        if (credential == null && unshareFails) throw StateError('keychain');
        if (credential != null && shareFails) throw StateError('keychain');
        shared.add(credential);
      }

      final storage = _SessionStorage();
      final client = BuilderlabAccountClient(
        httpClient: transport,
        storage: storage,
        onSessionChanged: share,
      );
      expect(
        (await client.exchange(code: 'one-use', verifier: verifier)).subject,
        'account-1',
      );
      // A failed share never blocks sign-in, and the next request retries it.
      await Future<void>.delayed(Duration.zero);
      expect(shared, isEmpty);
      shareFails = false;
      await client.post('/v1/buzz/known-communities/list', {});
      await Future<void>.delayed(Duration.zero);
      expect(shared, ['secret']);
      await client.post('/v1/buzz/known-communities/list', {});
      await Future<void>.delayed(Duration.zero);
      expect(shared, ['secret']);
      final restored = BuilderlabAccountClient(
        httpClient: transport,
        storage: storage,
        onSessionChanged: share,
      );
      final restoredAccount = (await restored.restore())!;
      expect(restoredAccount.subject, 'account-1');
      expect(restoredAccount.email, 'owner@example.com');
      expect(requests.length, 5);
      await Future<void>.delayed(Duration.zero);
      expect(shared, ['secret', 'secret']);
      // A failed local deletion fails the sign-out and keeps the account
      // signed in, so the extension gets its copy back after the removal.
      storage.failDelete = true;
      await expectLater(
        restored.clearLocalSession(),
        throwsA(AccountFailure.storage),
      );
      await Future<void>.delayed(Duration.zero);
      expect(restored.account?.subject, 'account-1');
      expect(shared, ['secret', 'secret', null, 'secret']);
      expect(await client.restore(), isNotNull);
      storage.failDelete = false;
      // A failed removal fails the sign-out instead of leaving it shared, and
      // the next restore retries it.
      unshareFails = true;
      await expectLater(
        restored.clearLocalSession(),
        throwsA(AccountFailure.storage),
      );
      unshareFails = false;
      expect(
        await BuilderlabAccountClient(
          httpClient: transport,
          onSessionChanged: share,
        ).restore(),
        isNull,
      );
      expect(shared.last, isNull);
      await restored.clearLocalSession();
      expect(shared.last, isNull);
      expect(restored.account, isNull);
      expect(
        await BuilderlabAccountClient(httpClient: transport).restore(),
        isNull,
      );
      // A credential adopted while an earlier share is in flight is shared
      // once that write completes.
      final gate = Completer<void>();
      final delayed = <String?>[];
      var issued = 0;
      final rotating = BuilderlabAccountClient(
        httpClient: MockClient(
          (request) async => http.Response(
            jsonEncode(
              request.url.path.endsWith('/exchange')
                  ? {
                      'session_credential': 'next-${++issued}',
                      'expires_at': expiry,
                    }
                  : {'subject': 'account-1', 'expires_at': expiry},
            ),
            200,
          ),
        ),
        onSessionChanged: (credential) async {
          await gate.future;
          delayed.add(credential);
        },
      );
      await rotating.exchange(code: 'one-use', verifier: verifier);
      await rotating.exchange(code: 'two-use', verifier: verifier);
      gate.complete();
      await pumpEventQueue();
      expect(delayed, ['next-1', 'next-2']);
    },
  );

  testWidgets('total deadline releases account queue despite trickling body', (
    tester,
  ) async {
    final transport = TrickleClient(
      (request) => http.Response(
        jsonEncode(
          request.url.path.endsWith('/exchange')
              ? {'session_credential': 'secret', 'expires_at': expiry}
              : {'subject': 'account-1', 'expires_at': expiry},
        ),
        200,
      ),
    );
    final client = BuilderlabAccountClient(httpClient: transport);
    addTearDown(client.dispose);
    Object? failure;
    var cleared = false;
    unawaited(
      client
          .exchange(code: 'code', verifier: verifier)
          .then<void>(
            (_) => fail('trickling response must not complete'),
            onError: (Object error) => failure = error,
          ),
    );
    // Any queued account request waits for the deadline.
    unawaited(client.restore().then((_) => cleared = true));
    await tester.pump();
    await tester.pump(const Duration(seconds: 20));
    await tester.pump(const Duration(seconds: 5));
    expect(failure, isNull);
    expect(cleared, isFalse);
    await tester.pump(const Duration(seconds: 5));
    expect(failure, AccountFailure.unavailable);
    expect(transport.aborted, isTrue);
    expect(transport.cancelled, isTrue);
    expect(cleared, isTrue);
    transport.slow = false;
    final retry = client.exchange(code: 'retry', verifier: verifier);
    await tester.pump();
    expect((await retry).subject, 'account-1');
  });

  // A stalled conflict body must not hold the account queue: only community
  // creation and verify read it, and only briefly.
  for (final (suffix, wait) in [
    ('known-communities/add', Duration.zero),
    ('communities', BuilderlabAccountClient.conflictBodyTimeout),
    ('nostr-identities/verify', BuilderlabAccountClient.conflictBodyTimeout),
  ]) {
    testWidgets('a stalled 409 body on $suffix releases the queue', (
      tester,
    ) async {
      final path = '/v1/buzz/$suffix';
      final transport = _StalledConflict('/api/goose$path', expiry);
      final client = BuilderlabAccountClient(httpClient: transport);
      addTearDown(client.dispose);
      final exchange = client.exchange(code: 'code', verifier: verifier);
      await tester.pump();
      await exchange;
      Object? rejection;
      unawaited(
        client
            .post(path, {})
            .then<void>(
              (_) => fail('a conflict must fail'),
              onError: (Object error) => rejection = error,
            ),
      );
      var queuedDone = false;
      unawaited(client.currentIdentity().then((_) => queuedDone = true));
      await tester.pump();
      await tester.pump(wait);
      await tester.pump();
      expect(rejection, AccountFailure.rejected);
      expect(client.lastRejectedRequest, (
        path: path,
        status: 409,
        reason: null,
      ));
      expect(queuedDone, isTrue);
      await tester.pump(const Duration(seconds: 30));
    });
  }

  for (final (name, body) in [
    ('a body that is not JSON', '{"oops"'),
    ('a body that is not an object', '[]'),
  ]) {
    test('$name is reported as an account response error', () async {
      final reporter = _RecordingDiagnostics();
      final client = BuilderlabAccountClient(
        httpClient: MockClient((_) async => http.Response(body, 200)),
        diagnostics: reporter,
      );
      await expectLater(
        client.exchange(code: 'code', verifier: verifier),
        throwsA(AccountFailure.invalidResponse),
      );
      expect(reporter.errors, [
        (FormatException, DiagnosticOperation.accountResponse),
      ]);
    });
  }

  // 200 responses that parse but lack what the client requires.
  for (final (name, exchange, me) in <(String, Object, Object)>[
    ('an exchange with no credential', <String, Object>{}, <String, Object>{}),
    (
      'a session with no subject',
      {'session_credential': 'secret', 'expires_at': expiry},
      {'expires_at': expiry},
    ),
    (
      'a session with an unreadable expiry',
      {'session_credential': 'secret', 'expires_at': expiry},
      {'subject': 'account-1', 'expires_at': 'soon'},
    ),
  ]) {
    test('$name is reported as an account response error', () async {
      final reporter = _RecordingDiagnostics();
      final client = BuilderlabAccountClient(
        httpClient: MockClient(
          (request) async => http.Response(
            jsonEncode(request.url.path.endsWith('/exchange') ? exchange : me),
            200,
          ),
        ),
        diagnostics: reporter,
      );
      await expectLater(
        client.exchange(code: 'code', verifier: verifier),
        throwsA(AccountFailure.invalidResponse),
      );
      expect(reporter.errors, [
        (FormatException, DiagnosticOperation.accountResponse),
      ]);
    });
  }

  test('invalid verification cannot persist an exchanged credential', () async {
    final transport = MockClient(
      (request) async => http.Response(
        jsonEncode(
          request.url.path.endsWith('/exchange')
              ? {'session_credential': 'secret', 'expires_at': expiry}
              : {'expires_at': expiry},
        ),
        200,
      ),
    );
    final client = BuilderlabAccountClient(httpClient: transport);
    await expectLater(
      client.exchange(code: 'code', verifier: verifier),
      throwsA(AccountFailure.invalidResponse),
    );
    expect(await client.restore(), isNull);
  });

  test('redirect and denial are not accepted as login success', () async {
    for (final status in [302, 403]) {
      final client = BuilderlabAccountClient(
        httpClient: MockClient(
          (_) async => http.Response('sensitive response', status),
        ),
      );
      await expectLater(
        client.exchange(code: 'code', verifier: verifier),
        throwsA(
          status == 403 ? AccountFailure.denied : AccountFailure.unavailable,
        ),
      );
      expect(await client.restore(), isNull);
    }
  });
  const storageKey = 'buzz_hosted_session_app_builderlab_xyz_v1';
  String record(String subject, String credential) => jsonEncode({
    'origin': 'https://app.builderlab.xyz',
    'credential': credential,
    'subject': subject,
    'expires_at': expiry,
  });
  Future<String?> stored() =>
      const FlutterSecureStorage().read(key: storageKey);

  test('session storage is device-only on iOS', () {
    expect(
      BuilderlabAccountClient.defaultStorage.iOptions.accessibility,
      KeychainAccessibility.first_unlock_this_device,
    );
  });

  test('callback exchange waits for an in-flight startup restore', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    final restoreVerified = Completer<void>();
    final client = BuilderlabAccountClient(
      httpClient: MockClient((request) async {
        if (request.url.path.endsWith('/exchange')) {
          return http.Response(
            jsonEncode({'session_credential': 'new', 'expires_at': expiry}),
            200,
          );
        }
        if (request.headers['X-BB-Session-Credential'] == 'old') {
          await restoreVerified.future;
        }
        return http.Response(
          jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
          200,
        );
      }),
    );
    final restoring = client.restore();
    final exchanging = client.exchange(code: 'code', verifier: verifier);
    restoreVerified.complete();
    expect((await restoring)!.subject, 'account-1');
    expect((await exchanging).subject, 'account-1');
    expect(jsonDecode((await stored())!)['credential'], 'new');
  });

  test('concurrent restores share one adopted account', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    var verifications = 0;
    final client = BuilderlabAccountClient(
      httpClient: MockClient((request) async {
        verifications++;
        return http.Response(
          jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
          200,
        );
      }),
    );
    final first = client.restore();
    final second = client.restore();
    final adopted = await first;
    expect(await second, same(adopted));
    expect(client.account, same(adopted));
    expect(verifications, 1);
    // A later restore still re-verifies, so expiry is detected on retry.
    await client.restore();
    expect(verifications, 2);
  });

  test('a sign-out is never undone by a pending session check', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    final storage = _SessionStorage();
    var check = Completer<void>();
    final client = BuilderlabAccountClient(
      storage: storage,
      httpClient: MockClient((request) async {
        await check.future;
        return http.Response(
          jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
          200,
        );
      }),
    );
    // A check already pending when sign-out starts doesn't hold it up.
    final early = client.restore();
    await pumpEventQueue();
    await client.clearLocalSession();
    check.complete();
    expect(await early, isNull);
    expect(client.account, isNull);

    // Nor does a check that starts while the session is being deleted.
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    check = Completer<void>();
    final deleted = Completer<void>();
    storage.holdDelete = deleted.future;
    final clearing = client.clearLocalSession();
    final late = client.restore();
    await pumpEventQueue();
    deleted.complete();
    await clearing;
    check.complete();
    expect(await late, isNull);
    expect(client.account, isNull);
    expect(await stored(), isNull);
  });

  test('an exchange queued before a sign-out cannot sign back in', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    final entered = Completer<void>();
    final release = Completer<void>();
    final client = BuilderlabAccountClient(
      httpClient: MockClient((request) async {
        if (request.url.path.endsWith('/exchange')) {
          return http.Response(
            jsonEncode({'session_credential': 'new', 'expires_at': expiry}),
            200,
          );
        }
        if (request.headers['X-BB-Session-Credential'] == 'old') {
          if (!entered.isCompleted) entered.complete();
          await release.future;
        }
        return http.Response(
          jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
          200,
        );
      }),
    );
    addTearDown(() {
      if (!release.isCompleted) release.complete();
      client.dispose();
    });
    final restoring = client.restore();
    await entered.future;
    final exchanging = client
        .exchange(code: 'code', verifier: verifier)
        .then<Object?>((value) => value, onError: (Object error) => error);
    await client.clearLocalSession();
    release.complete();
    await restoring;
    expect(await exchanging, AccountFailure.unavailable);
    expect(client.account, isNull);
    expect(await stored(), isNull);
  });

  test('signing out leaves the extension without the session', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    // Extension writes land in call order, as the iOS bridge does.
    final writes = SerialQueue();
    var shareFails = true;
    String? shared = 'old';
    final unshareStarted = Completer<void>();
    final releaseUnshare = Completer<void>();
    final client = BuilderlabAccountClient(
      httpClient: MockClient(
        (request) async => http.Response(
          jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
          200,
        ),
      ),
      onSessionChanged: (credential) => writes.run(() async {
        if (credential == null) {
          if (!unshareStarted.isCompleted) unshareStarted.complete();
          await releaseUnshare.future;
        } else if (shareFails) {
          throw StateError('keychain unavailable');
        }
        shared = credential;
      }),
    );
    addTearDown(() {
      if (!releaseUnshare.isCompleted) releaseUnshare.complete();
      client.dispose();
    });
    // The first share fails, so the credential waits to be shared again.
    await client.restore();
    await pumpEventQueue();
    shareFails = false;
    final clearing = client.clearLocalSession();
    await unshareStarted.future;
    // An account request arriving mid-removal must not share it again.
    final request = client.currentIdentity().then<Object?>(
      (value) => value,
      onError: (Object error) => error,
    );
    await pumpEventQueue();
    releaseUnshare.complete();
    await clearing;
    await request;
    await writes.run(() async {});
    expect(client.account, isNull);
    expect(await stored(), isNull);
    expect(shared, isNull);
  });

  test('login for another account keeps the existing session', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    final client = BuilderlabAccountClient(
      httpClient: MockClient(
        (request) async => http.Response(
          jsonEncode(
            request.url.path.endsWith('/exchange')
                ? {'session_credential': 'new', 'expires_at': expiry}
                : {'subject': 'account-2', 'expires_at': expiry},
          ),
          200,
        ),
      ),
    );
    await expectLater(
      client.exchange(code: 'code', verifier: verifier),
      throwsA(AccountFailure.differentAccount),
    );
    expect(client.account, isNull);
    expect(await stored(), record('account-1', 'old'));
  });

  test('only a rejected credential clears a stored session', () async {
    for (final (status, failure) in [
      (401, null),
      (500, AccountFailure.unavailable),
      (403, AccountFailure.denied),
    ]) {
      FlutterSecureStorage.setMockInitialValues({
        storageKey: record('account-1', 'old'),
      });
      final client = BuilderlabAccountClient(
        httpClient: MockClient((_) async => http.Response('{}', status)),
      );
      if (failure == null) {
        expect(await client.restore(), isNull);
        expect(await stored(), isNull);
      } else {
        await expectLater(client.restore(), throwsA(failure));
        expect(await stored(), record('account-1', 'old'));
      }
    }
  });

  test('a read-only client never removes the session it shares', () async {
    FlutterSecureStorage.setMockInitialValues({
      storageKey: record('account-1', 'old'),
    });
    final oldChecked = Completer<void>();
    var revoked = false;
    http.Response verified() => http.Response(
      jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
      200,
    );
    final foreground = BuilderlabAccountClient(
      httpClient: MockClient((request) async {
        if (request.url.path.endsWith('/exchange')) {
          return http.Response(
            jsonEncode({'session_credential': 'new', 'expires_at': expiry}),
            200,
          );
        }
        return verified();
      }),
    );
    final wake = BuilderlabAccountClient(
      readOnlySession: true,
      httpClient: MockClient((request) async {
        final credential = request.headers['X-BB-Session-Credential'];
        if (credential == 'old') {
          await oldChecked.future;
          return http.Response('{}', 401);
        }
        if (request.url.path.endsWith('/me')) {
          return revoked ? http.Response('{}', 401) : verified();
        }
        return http.Response('{}', 401);
      }),
    );

    // The user signs in again while the wake's check of the old session is
    // pending; its rejection must not delete the new one.
    final restoring = wake.restore();
    await foreground.exchange(code: 'code', verifier: verifier);
    oldChecked.complete();
    expect(await restoring, isNull);
    expect(jsonDecode((await stored())!)['credential'], 'new');

    // Nor may a request whose session check is rejected.
    expect((await wake.restore())!.subject, 'account-1');
    revoked = true;
    await expectLater(
      wake.currentIdentity(),
      throwsA(AccountFailure.signedOut),
    );
    expect(wake.account, isNull);
    expect(jsonDecode((await stored())!)['credential'], 'new');
    expect(foreground.account!.subject, 'account-1');
  });

  test(
    'unreadable record is a storage failure, not an absent session',
    () async {
      FlutterSecureStorage.setMockInitialValues({storageKey: 'not json'});
      final client = BuilderlabAccountClient(
        httpClient: MockClient((_) async => fail('no request expected')),
      );
      await expectLater(client.restore(), throwsA(AccountFailure.storage));
      await expectLater(
        client.exchange(code: 'code', verifier: verifier),
        throwsA(AccountFailure.storage),
      );
      await client.clearLocalSession();
      expect(await client.restore(), isNull);
    },
  );

  test('rejected identity read clears the session', () async {
    var sessionRevoked = false;
    final client = BuilderlabAccountClient(
      httpClient: MockClient((request) async {
        if (request.url.path.endsWith('/current')) {
          return http.Response('{}', 401);
        }
        if (request.url.path.endsWith('/me') &&
            request.headers['X-BB-Session-Credential'] == 'secret' &&
            sessionRevoked) {
          return http.Response('{}', 401);
        }
        return http.Response(
          jsonEncode(
            request.url.path.endsWith('/exchange')
                ? {'session_credential': 'secret', 'expires_at': expiry}
                : {'subject': 'account-1', 'expires_at': expiry},
          ),
          200,
        );
      }),
    );
    await client.exchange(code: 'code', verifier: verifier);
    // A route-level 401 with a valid session is an authorization failure.
    await expectLater(client.currentIdentity(), throwsA(AccountFailure.denied));
    expect(client.account, isNotNull);
    expect(await stored(), isNotNull);
    sessionRevoked = true;
    await expectLater(
      client.currentIdentity(),
      throwsA(AccountFailure.signedOut),
    );
    expect(client.account, isNull);
    expect(await stored(), isNull);
  });

  test('only agent listings may exceed the default response bound', () async {
    // 100 KB: past the 64 KB default, as a few full-length instructions are.
    final large = jsonEncode({'status': 1, 'padding': 'x' * 100000});
    final client = BuilderlabAccountClient(
      httpClient: MockClient((request) async {
        if (request.url.path.endsWith('/exchange')) {
          return http.Response(
            jsonEncode({'session_credential': 'secret', 'expires_at': expiry}),
            200,
          );
        }
        if (request.url.path.contains('/beekeeper/')) {
          return http.Response(large, 200);
        }
        return http.Response(
          jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
          200,
        );
      }),
    );
    await client.exchange(code: 'one-use', verifier: verifier);
    expect((await client.post('/v3/beekeeper/list-agents', {}))['status'], 1);
    await expectLater(
      client.post('/v3/beekeeper/get-model-catalog', {}),
      throwsA(anything),
    );
  });

  test(
    'a conflict carries its error code, and an unreadable body none',
    () async {
      String verifyBody = '';
      final client = BuilderlabAccountClient(
        httpClient: MockClient((request) async {
          if (request.url.path.endsWith('/exchange')) {
            return http.Response(
              jsonEncode({
                'session_credential': 'secret',
                'expires_at': expiry,
              }),
              200,
            );
          }
          if (request.url.path.endsWith('/verify')) {
            return http.Response(verifyBody, 409);
          }
          return http.Response(
            jsonEncode({'subject': 'account-1', 'expires_at': expiry}),
            200,
          );
        }),
      );
      await client.exchange(code: 'one-use', verifier: verifier);
      const path = '/v1/buzz/nostr-identities/verify';
      // The server's BuzzNostrIdentityError(code, message) body.
      verifyBody = jsonEncode({
        'error': {
          'code': 'pubkey_already_bound',
          'message': 'Nostr public key is already bound.',
        },
        'correlation_id': 'c',
      });
      await expectLater(
        client.post(path, {}),
        throwsA(AccountFailure.rejected),
      );
      expect(client.lastRejectedRequest, (
        path: path,
        status: 409,
        reason: 'pubkey_already_bound',
      ));
      for (final body in ['', 'not json', '{"error":"pubkey_already_bound"}']) {
        verifyBody = body;
        await expectLater(
          client.post(path, {}),
          throwsA(AccountFailure.rejected),
        );
        expect(client.lastRejectedRequest, (
          path: path,
          status: 409,
          reason: null,
        ));
      }
    },
  );

  test('authenticated post accepts only Buzz account routes', () async {
    final client = BuilderlabAccountClient(
      httpClient: MockClient((_) async => fail('no request expected')),
    );
    for (final path in [
      '/v1/auth/me',
      '/v1/buzz',
      '/v1/buzz/../auth/me',
      '/v1/buzz/nsec-backups?x=1',
      'https://evil.example/v1/buzz/nsec-backups',
      '//evil.example/v1/buzz/nsec-backups',
    ]) {
      expect(() => client.post(path, {}), throwsArgumentError, reason: path);
    }
    await expectLater(
      client.post('/v1/buzz/nsec-backups/enrollment', {}),
      throwsA(AccountFailure.signedOut),
    );
  });
}

class _SessionStorage extends FlutterSecureStorage {
  bool failDelete = false;
  Future<void>? holdDelete;

  @override
  Future<void> delete({
    required String key,
    AppleOptions? iOptions,
    AndroidOptions? aOptions,
    LinuxOptions? lOptions,
    WebOptions? webOptions,
    AppleOptions? mOptions,
    WindowsOptions? wOptions,
  }) async {
    if (failDelete) throw StateError('storage unavailable');
    await holdDelete;
    await super.delete(key: key);
  }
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

class _StalledConflict extends http.BaseClient {
  _StalledConflict(this.path, this.expiry);
  final String path;
  final String expiry;

  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) async {
    await request.finalize().drain<void>();
    if (request.url.path == path) {
      late final StreamController<List<int>> stalled;
      stalled = StreamController<List<int>>(
        onCancel: () => unawaited(stalled.close()),
      );
      return http.StreamedResponse(stalled.stream, 409, contentLength: 128);
    }
    final body = request.url.path.endsWith('/exchange')
        ? {'session_credential': 'secret', 'expires_at': expiry}
        : {'subject': 'account-1', 'expires_at': expiry};
    return http.StreamedResponse(
      Stream.value(utf8.encode(jsonEncode(body))),
      200,
    );
  }
}
