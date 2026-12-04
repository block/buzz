import 'dart:convert';
import 'dart:io';

import 'package:buzz/shared/plugins/plugin_cache.dart';
import 'package:buzz/shared/plugins/plugin_host.dart';
import 'package:buzz/shared/relay/nostr_models.dart';
import 'package:buzz/shared/relay/relay_session.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

/// The relay boundary: records each query and subscription.
class _FakeSession extends RelaySessionNotifier {
  final List<List<Map<String, dynamic>>> queries = [];
  final Map<String, _Sub> subs = {};
  List<NostrEvent> results = [];

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    queries.add(filters.map((f) => f.toJson()).toList());
    return results;
  }

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async => _add(_Sub(filter, onEvent, onClosed, null));

  @override
  Future<void Function()> subscribeWithStatus(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
    required void Function(RelaySubscriptionStatus status) onStatusChanged,
    bool resumeSince = true,
  }) async {
    expect(resumeSince, isFalse);
    return _add(_Sub(filter, onEvent, onClosed, onStatusChanged));
  }

  void Function() _add(_Sub sub) {
    final key = jsonEncode(sub.filter.toJson());
    subs[key] = sub;
    return () => subs.remove(key);
  }
}

class _Sub {
  _Sub(this.filter, this.onEvent, this.onClosed, this.onStatus);
  final NostrFilter filter;
  final void Function(NostrEvent) onEvent;
  final void Function(String)? onClosed;
  final void Function(RelaySubscriptionStatus)? onStatus;
}

NostrEvent _doc(String id) => NostrEvent(
  id: id,
  pubkey: 'author',
  createdAt: 1,
  kind: 45010,
  tags: const [
    ['h', 'channel-1'],
  ],
  content: '# Hi',
  sig: 'sig',
);

void main() {
  late Directory dir;
  late _FakeSession session;
  late ProviderContainer container;
  late List<String> scripts;
  late List<Uri> opened;
  late PluginHost host;

  setUp(() {
    dir = Directory.systemTemp.createTempSync('plugin_host_test');
    session = _FakeSession();
    container = ProviderContainer(
      overrides: [relaySessionProvider.overrideWith(() => session)],
    );
    scripts = [];
    opened = [];
    host = PluginHost(
      session: container.read(relaySessionProvider.notifier),
      viewer: () async => (pubkey: 'viewer', relayAuthor: 'relay'),
      cache: () async => PluginCache(File('${dir.path}/docs/cache')),
      openUrl: (url) async => opened.add(url),
      runJavaScript: (script) async => scripts.add(script),
    );
  });

  tearDown(() {
    host.dispose();
    container.dispose();
    dir.deleteSync(recursive: true);
  });

  Future<String> call(
    int id,
    String method, [
    Map<String, Object?> params = const {},
  ]) async {
    scripts.clear();
    await host.handleMessage(
      jsonEncode({'id': id, 'method': method, 'params': params}),
    );
    return scripts.single;
  }

  test('a page reads, follows and caches through the host', () async {
    expect(
      await call(1, 'whoami'),
      'window.__buzzHost.reply(1, true, '
      '{"pubkey":"viewer","relayAuthor":"relay"})',
    );

    // A query passes tags and relay extensions through, defaulting limit.
    session.results = [_doc('a')];
    final reply = await call(2, 'query', {
      'filters': [
        {
          'kinds': [39000],
          '#t': ['system'],
          'consistency': 'strong',
        },
      ],
    });
    expect(session.queries.single, [
      {
        'kinds': [39000],
        'limit': 100,
        '#t': ['system'],
        'consistency': 'strong',
      },
    ]);
    expect(reply, contains('"id":"a"'));

    // A sync sends no limit, and reports events, each EOSE, retries and a
    // terminal CLOSED to the page.
    await call(3, 'subscribe', {
      'subId': 's1',
      'sync': true,
      'filter': {
        'kinds': [45010],
        '#h': ['channel-1'],
        'artifact': 'current',
        'limit': null,
      },
    });
    final sub = session.subs.values.single;
    expect(sub.filter.toJson(), {
      'kinds': [45010],
      '#h': ['channel-1'],
      'artifact': 'current',
    });
    scripts.clear();
    sub.onEvent(_doc('b'));
    sub.onStatus!(RelaySubscriptionStatus.ready);
    sub.onStatus!(RelaySubscriptionStatus.retrying);
    sub.onClosed!('auth-required: no');
    await pumpEventQueue();
    expect(scripts[0], startsWith('window.__buzzHost.event("s1", {"id":"b"'));
    expect(scripts.sublist(1), [
      'window.__buzzHost.status("s1", "ready", null)',
      'window.__buzzHost.status("s1", "retrying", null)',
      'window.__buzzHost.status("s1", "closed", "auth-required: no")',
    ]);

    // Resubscribing under the same id replaces the old subscription, and
    // unsubscribe ends it.
    await call(4, 'subscribe', {
      'subId': 's1',
      'filter': {
        'kinds': [45010],
      },
    });
    expect(session.subs, hasLength(1));
    await call(5, 'unsubscribe', {'subId': 's1'});
    expect(session.subs, isEmpty);

    // The cache starts empty and keeps what the page writes.
    expect(await call(6, 'cacheGet'), 'window.__buzzHost.reply(6, true, null)');
    await call(7, 'cacheSet', {'value': '[{"id":"b"}]'});
    expect(
      await call(8, 'cacheGet'),
      'window.__buzzHost.reply(8, true, "[{\\"id\\":\\"b\\"}]")',
    );

    // Only web links open, and nothing can sign or publish.
    await call(9, 'openUrl', {'url': 'https://example.org/a'});
    expect(opened, [Uri.parse('https://example.org/a')]);
    for (final (id, method, params) in [
      (10, 'openUrl', {'url': 'buzz://message?id=1'}),
      (11, 'openUrl', {'url': 'javascript:alert(1)'}),
      (12, 'sign', {'kind': 1, 'content': '', 'tags': <Object>[]}),
      (13, 'publish', {'event': <String, Object>{}}),
    ]) {
      expect(
        await call(id, method, params),
        startsWith('window.__buzzHost.reply($id, false, '),
      );
    }
    expect(opened, hasLength(1));
  });

  test('a closed page stops its subscriptions and hears nothing', () async {
    await call(1, 'subscribe', {
      'subId': 's1',
      'sync': true,
      'filter': {
        'kinds': [45010],
      },
    });
    final sub = session.subs.values.single;
    host.dispose();
    expect(session.subs, isEmpty);
    scripts.clear();
    sub.onEvent(_doc('late'));
    await host.handleMessage(jsonEncode({'id': 2, 'method': 'whoami'}));
    expect(scripts, isEmpty);
  });

  test('the cache refuses an oversized value and keeps the last one', () async {
    final cache = PluginCache(File('${dir.path}/docs/cache'));
    await cache.write('kept');
    await expectLater(
      cache.write('x' * (pluginCacheMaxBytes + 1)),
      throwsArgumentError,
    );
    expect(await cache.read(), 'kept');
  });
}
