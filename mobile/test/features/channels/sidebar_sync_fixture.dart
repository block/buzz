import 'dart:async';
import 'dart:convert';

import 'package:buzz/shared/crypto/nip44.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/relay/read_state_snapshot.dart';
import 'package:buzz/shared/relay/relay_query_response.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:fake_async/fake_async.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:shared_preferences/shared_preferences.dart';

/// A scripted relay behind the real [RelaySessionNotifier], so REQ/EOSE,
/// CLOSED classification, event batching and OK all run production code.
/// Retains replaceable heads the way the relay does: `created_at DESC, id ASC`.
class SidebarRelay {
  SidebarRelay() {
    session.debugAttachSocketForTest(_ScriptedSocket(_onSend));
  }

  final keys = nostr.Keys.generate();
  final rateLimitGate = RelayRateLimitGate();
  late final session = ConnectedRelaySession(
    httpClient: MockClient(_handleHttp),
    rateLimitGate: rateLimitGate,
    socketFactory:
        ({
          required wsUrl,
          required nsec,
          required onMessage,
          required onConnected,
          required onDisconnected,
        }) =>
            _WorkspaceSocket((frame) => _onSend(frame, onMessage), onConnected),
  );
  late final signer = SignedEventRelay(session: session, nsec: keys.nsec);
  final _storedByRelay = <String?, List<NostrEvent>>{};

  /// Heads retained by the relay [session] currently serves, so a community
  /// switch reaches a different relay's store.
  List<NostrEvent> get stored =>
      _storedByRelay.putIfAbsent(session.relayUrl, () => <NostrEvent>[]);
  final published = <NostrEvent>[];

  /// The relay [session] served when each [published] event was sent.
  final publishedTo = <String?>[];
  final reqs = <List<dynamic>>[];
  final snapshotHosts = <String>[];
  final _liveSubIds = <String?, String>{};
  NostrEvent? workspaceWriteBeforeNextMove;
  bool supportsWorkspaceFiling = true;
  int historyFailures = 0;
  int writerFailures = 0;
  final writerQueries = <String>[];
  NostrEvent Function(NostrEvent)? replaceNextPublish;
  Completer<void>? holdHistory;
  Completer<void>? holdWriter;
  // Pause the response after the writer has selected its head.
  Completer<void>? holdWriterResponse;
  Completer<void>? holdOk;
  String? rejectLive;
  bool withholdEose = false;

  String get pubkey => keys.public;

  NostrEvent event(
    String dTag,
    Object payload,
    int createdAt, {
    String? id,
    List<List<String>> tags = const [],
  }) {
    // Snapshot transport verifies signatures; do not substitute a decoder.
    if (id == null) {
      return NostrEvent.fromJson(
        nostr.Event.from(
          kind: EventKind.readState,
          tags: [
            ['d', dTag],
            ...tags,
          ],
          content: nip44Encrypt(_key, jsonEncode(payload)),
          createdAt: createdAt,
          secretKey: keys.secret,
        ).toMap(),
      );
    }
    return NostrEvent(
      id: id,
      pubkey: pubkey,
      createdAt: createdAt,
      kind: EventKind.readState,
      tags: [
        ['d', dTag],
        ...tags,
      ],
      content: nip44Encrypt(_key, jsonEncode(payload)),
      sig: 'sig',
    );
  }

  Object? decrypt(NostrEvent event) =>
      jsonDecode(nip44Decrypt(_key, event.content));

  late final _key = getConversationKey(
    nostr.Nip19.decode(payload: keys.nsec).data,
    keys.public,
  );

  List<List<dynamic>> reqsFor(String dTag, String prefix) => [
    for (final req in reqs)
      if ((req[1] as String).startsWith(prefix) &&
          (_dTagsOf(req)?.contains(dTag) ?? false))
        req,
  ];

  /// Delivers [event] on the live subscription for its `d` tag, or else on
  /// the one filtered by `#t` alone.
  void emit(NostrEvent event) => session.debugHandleMessage([
    'EVENT',
    _liveSubIds[event.getTagValue('d')] ?? _liveSubIds[null],
    event.toJson(),
  ]);

  void closeLive(String dTag, String message) =>
      session.debugHandleMessage(['CLOSED', _liveSubIds[dTag], message]);

  void _onSend(List<dynamic> message, [void Function(List<dynamic>)? reply]) {
    final acknowledge = reply ?? _reply;
    if (message.first == 'EVENT' || message.first == 'WORKSPACE_CAS') {
      final event = NostrEvent.fromJson(message[1] as Map<String, dynamic>);
      if (message.first == 'WORKSPACE_CAS') {
        if (workspaceWriteBeforeNextMove case final concurrent?) {
          stored.add(concurrent);
        }
        workspaceWriteBeforeNextMove = null;
        final heads =
            stored
                .where((e) => e.getTagValue('d') == 'channel-workspaces')
                .toList()
              ..sort((a, b) => b.createdAt.compareTo(a.createdAt));
        if (event.getTagValue('expected-revision') != heads.firstOrNull?.id) {
          scheduleMicrotask(
            () => acknowledge([
              'OK',
              event.id,
              false,
              'conflict: workspace revision changed',
            ]),
          );
          return;
        }
      }
      published.add(event);
      publishedTo.add(session.relayUrl);
      final replace = replaceNextPublish;
      replaceNextPublish = null;
      stored.add(replace == null ? event : replace(event));
      final ok = [
        'OK',
        event.id,
        true,
        replace == null ? '' : 'duplicate: newer event already stored',
      ];
      final hold = holdOk;
      hold == null
          ? scheduleMicrotask(() => acknowledge(ok))
          : hold.future.then((_) => acknowledge(ok));
    }
    if (message.first != 'REQ') return;
    reqs.add(message);
    final subId = message[1] as String;
    if (subId.startsWith('h-')) {
      unawaited(_answerHistory(subId, _dTagsOf(message)));
      return;
    }
    final dTags = _dTagsOf(message);
    if (dTags == null) _liveSubIds[null] = subId;
    for (final dTag in dTags ?? const <String>[]) {
      _liveSubIds[dTag] = subId;
    }
    final rejection = rejectLive;
    if (rejection == null && withholdEose) return;
    scheduleMicrotask(
      () => _reply(
        rejection == null ? ['EOSE', subId] : ['CLOSED', subId, rejection],
      ),
    );
  }

  Future<void> _answerHistory(String subId, List<String>? dTags) async {
    await holdHistory?.future;
    if (historyFailures > 0) {
      historyFailures--;
      return _reply(['CLOSED', subId, 'error: overloaded']);
    }
    // A `#t` filter reaches every slot it tags; a `#d` filter, one head per
    // coordinate it names.
    if (dTags == null) {
      for (final e in stored.where((e) => e.getTagValue('t') != null)) {
        _reply(['EVENT', subId, e.toJson()]);
      }
      return _reply(['EOSE', subId]);
    }
    for (final dTag in dTags) {
      final heads = stored.where((e) => e.getTagValue('d') == dTag).toList()
        ..sort(
          (a, b) => a.createdAt != b.createdAt
              ? b.createdAt.compareTo(a.createdAt)
              : a.id.compareTo(b.id),
        );
      if (heads.isNotEmpty) _reply(['EVENT', subId, heads.first.toJson()]);
    }
    _reply(['EOSE', subId]);
  }

  Future<http.Response> _handleHttp(http.Request request) async {
    // Bind discovery to the requested host, not whichever community is active
    // when a held request completes.
    final community = request.url.host == 'second.example'
        ? 'bbbbbbbb-eeee-abcd-abcd-abcdefabcdef'
        : 'aaaaaaaa-eeee-abcd-abcd-abcdefabcdef';
    if (request.method == 'GET' && request.url.path == '/') {
      return http.Response(
        jsonEncode({
          'supported_extensions': [
            if (supportsWorkspaceFiling) 'buzz-workspace-cas-v1',
          ],
          'read_state_snapshot': {'version': 1, 'community_id': community},
        }),
        200,
      );
    }
    expectSync(request.method, 'POST');
    expectSync(request.url.path, '/query');
    expectSync(request.headers['Authorization'], isNotNull);
    final filter = (jsonDecode(request.body) as List).single as Map;
    if (filter['#d'] case [final String coordinate]) {
      expectSync(filter, {
        'kinds': [30078],
        'authors': [pubkey],
        '#d': [coordinate],
        'limit': 1,
        'consistency': 'strong',
      });
      writerQueries.add(coordinate);
      await holdWriter?.future;
      if (writerFailures > 0) {
        writerFailures--;
        return http.Response('error: overloaded', 503);
      }
      final heads = _heads(_storedByRelay[request.url.origin] ?? const []);
      final head = heads[coordinate];
      final hold = holdWriterResponse;
      if (hold != null) await hold.future;
      return http.Response(jsonEncode([if (head != null) head.toJson()]), 200);
    }
    expectSync(jsonDecode(request.body), [
      {
        'kinds': [30078],
        'authors': [pubkey],
        'read_state_snapshot': 1,
      },
    ]);
    snapshotHosts.add(request.url.host);
    final source = _storedByRelay.putIfAbsent(
      request.url.origin,
      () => <NostrEvent>[],
    );
    await holdHistory?.future;
    if (historyFailures > 0) {
      historyFailures--;
      return http.Response('error: overloaded', 503);
    }
    return http.Response(
      jsonEncode({
        'read_state_snapshot': 1,
        'complete': true,
        'community_id': community,
        'pubkey': pubkey,
        'snapshot_id': 'a' * 64,
        'events': [for (final e in _heads(source).values) e.toJson()],
      }),
      200,
    );
  }

  Map<String, NostrEvent> _heads(List<NostrEvent> source) {
    final heads = <String, NostrEvent>{};
    final own =
        source.where((e) => e.kind == 30078 && e.pubkey == pubkey).toList()
          ..sort(
            (a, b) => a.createdAt != b.createdAt
                ? b.createdAt.compareTo(a.createdAt)
                : a.id.compareTo(b.id),
          );
    for (final event in own) {
      heads.putIfAbsent(event.getTagValue('d') ?? '', () => event);
    }
    return heads;
  }

  void _reply(List<dynamic> message) => session.debugHandleMessage(message);

  /// Null for a filter by `#t` alone, such as read state's slot discovery.
  static List<String>? _dTagsOf(List<dynamic> req) =>
      ((req[2] as Map<String, dynamic>)['#d'] as List?)?.cast<String>();
}

class ConnectedRelaySession extends RelaySessionNotifier {
  ConnectedRelaySession({
    super.httpClient,
    super.rateLimitGate,
    super.socketFactory,
  }) : super(
         snapshotDecoder: (input) async => validateReadStateSnapshot(input),
         queryDecoder: (response) async => parseRelayQueryEvents(
           response.bodyBytes,
           response.headers['content-type'],
         ),
       );

  void setStatus(SessionStatus status) => state = SessionState(status: status);

  @override
  SessionState build() {
    // Follows the active community, as the production session does.
    debugRelayUrl = ref.watch(relayConfigProvider).baseUrl;
    return const SessionState(status: SessionStatus.connected);
  }
}

class _WorkspaceSocket extends _ScriptedSocket {
  _WorkspaceSocket(super.sendFrame, this.connected);
  final void Function() connected;
  @override
  Future<void> connect() async => connected();
  @override
  Future<void> disconnect() async {}
}

class _ScriptedSocket extends RelaySocket {
  _ScriptedSocket(this._send)
    : super(
        wsUrl: 'wss://relay.example',
        nsec: null,
        onMessage: (_) {},
        onConnected: () {},
        onDisconnected: (_) {},
      );

  final void Function(List<dynamic>) _send;

  @override
  void send(List<dynamic> payload) => _send(payload);

  @override
  void dispose() {}
}

/// Preferences whose next [failures] writes return false or throw [error].
class FlakyPrefs extends Fake implements SharedPreferences {
  FlakyPrefs(this._inner);

  final SharedPreferences _inner;
  int failures = 0;
  Object? error;

  @override
  String? getString(String key) => _inner.getString(key);

  @override
  Future<bool> remove(String key) => _inner.remove(key);

  @override
  Future<bool> setString(String key, String value) async {
    if (failures == 0) return _inner.setString(key, value);
    failures--;
    if (error == null) return false;
    throw error!;
  }
}

Future<SharedPreferences> freshPrefs() async {
  SharedPreferences.setMockInitialValues({});
  return SharedPreferences.getInstance();
}

int nowSeconds() => DateTime.now().millisecondsSinceEpoch ~/ 1000;

void fakeAsyncTest(String name, void Function(FakeAsync clock) body) =>
    test(name, () => fakeAsync(body));

/// An independent preferences cache for a second device using the same relay.
class SidebarDevicePrefs extends Fake implements SharedPreferences {
  final _strings = <String, String>{};

  @override
  String? getString(String key) => _strings[key];

  @override
  Future<bool> remove(String key) async {
    _strings.remove(key);
    return true;
  }

  @override
  Future<bool> setString(String key, String value) async {
    _strings[key] = value;
    return true;
  }
}
