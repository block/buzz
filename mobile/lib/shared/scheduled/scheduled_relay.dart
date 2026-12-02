import 'dart:convert';
import 'dart:isolate';
import 'dart:typed_data';

import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:http/http.dart' as http;
import 'package:nostr/nostr.dart' as nostr;

import '../crypto/event_signing.dart';
import '../hosted/hosted_relay_auth.dart';
import '../relay/nip11_document.dart';
import '../relay/nostr_models.dart';
import '../relay/relay_author_provider.dart';
import '../relay/relay_http_query_client.dart';
import '../relay/relay_provider.dart';
import '../relay/relay_session.dart' show buildNip98AuthHeader;
import '../theme/theme_provider.dart';

const scheduledWindow = Duration(days: 120);
final _uuid = RegExp(
  r'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$',
);
bool isScheduledId(String value) => _uuid.hasMatch(value);

final scheduledClockProvider = Provider<DateTime Function()>(
  (_) => DateTime.now,
);

typedef ScheduledCodec = Future<T> Function<T>(T Function() work);

final scheduledCodecProvider = Provider<ScheduledCodec>(
  (_) =>
      <T>(work) => Isolate.run(work),
);

const scheduledCacheBytes = 512 * 1024;

Future<List<ScheduledMessage>> _decodeRows(
  ScheduledCodec run,
  String? owner, {
  Uint8List? response,
  String? cache,
}) => run(() {
  final decoded = jsonDecode(cache ?? utf8.decode(response!));
  return _checkedRows(
    cache != null ? decoded : (decoded as Map)['messages'],
    owner,
  );
});

Future<String> _encodeRows(
  ScheduledCodec run,
  List<ScheduledMessage> messages,
) => run(() {
  final rows = <String>[];
  var bytes = 2;
  for (final message in messages) {
    final row = jsonEncode(message);
    bytes += utf8.encode(row).length + 1;
    if (bytes > scheduledCacheBytes) break;
    rows.add(row);
  }
  return '[${rows.join(',')}]';
});

enum ScheduledStatus { scheduled, failed, sent }

class ScheduledMessage {
  const ScheduledMessage(
    this.id,
    this.revision,
    this.event,
    this.status, {
    this.error,
  });

  final String id;
  final int revision;
  final NostrEvent event;
  final ScheduledStatus status;
  final String? error;

  String get channelId => event.tags.firstWhere((t) => t.firstOrNull == 'h')[1];
  DateTime get time =>
      DateTime.fromMillisecondsSinceEpoch(event.createdAt * 1000);

  Map<String, dynamic> toJson() => {
    'id': id,
    'revision': revision,
    'event': event.toJson(),
    'send_at': event.createdAt,
    'status': status.name,
    'error': error,
  };
}

class ScheduledFailure implements Exception {
  const ScheduledFailure(this.message, {this.code});
  final String message;
  final int? code;

  @override
  String toString() => message;
}

/// A single active community and author. The transport never follows redirects.
class ScheduledRelay {
  ScheduledRelay(
    this.config,
    this.pubkey,
    this._information,
    this._http,
    this.now,
    this._codec,
  );

  final RelayConfig config;
  final String? pubkey;
  final http.Client _information;
  final RelayHttpQueryClient _http;
  final DateTime Function() now;
  final ScheduledCodec _codec;
  bool _closed = false;

  void close() {
    _closed = true;
    _http.close();
  }

  Future<bool> discover() async {
    if (pubkey == null) return false;
    final document = await fetchNip11Document(
      _information,
      Uri.parse(config.baseUrl),
      followRedirects: false,
    );
    final extensions = document is Map
        ? document['supported_extensions']
        : null;
    return extensions is List &&
        extensions.contains('buzz-scheduled-messages-v1');
  }

  NostrEvent sign(String text, List<List<String>> tags, int seconds) {
    final current = now().millisecondsSinceEpoch ~/ 1000;
    if (seconds <= current || seconds > current + scheduledWindow.inSeconds) {
      throw const ScheduledFailure('Choose a future time within 120 days.');
    }
    final nsec = config.nsec;
    if (_closed || nsec == null || pubkey == null) {
      throw const ScheduledFailure('The active community changed.');
    }
    if (utf8.encode(text).length > 24 * 1024) {
      throw const ScheduledFailure('This message is too large to schedule.');
    }
    final signed = signNostrEvent(
      kind: EventKind.streamMessage,
      content: text,
      tags: tags,
      createdAt: seconds,
      secretKey: nostr.Nip19.decode(payload: nsec).data,
      pubkey: pubkey,
    );
    return checkedEvent(jsonDecode(signed.toJson()));
  }

  NostrEvent checkedEvent(Object? raw) => _checkedEvent(raw, pubkey);

  Future<List<ScheduledMessage>> list() async {
    final response = await _request(const {'action': 'list'});
    return _decodeRows(_codec, pubkey, response: response.bodyBytes);
  }

  Future<List<ScheduledMessage>> decodeCache(String value) =>
      _decodeRows(_codec, pubkey, cache: value);

  Future<String> encodeCache(List<ScheduledMessage> messages) =>
      _encodeRows(_codec, messages);

  Future<Map<String, dynamic>> request(Map<String, dynamic> operation) async {
    final response = await _request(operation);
    final result = jsonDecode(utf8.decode(response.bodyBytes));
    if (result is! Map<String, dynamic>) {
      throw const FormatException('Invalid scheduled messages response');
    }
    return result;
  }

  Future<http.Response> _request(Map<String, dynamic> operation) async {
    if (_closed || pubkey == null) {
      throw const ScheduledFailure('The active community changed.');
    }
    final url = Uri.parse(config.baseUrl).resolve('/scheduled-messages');
    final bytes = utf8.encode(jsonEncode(operation));
    if (bytes.length > 40 * 1024) {
      throw const ScheduledFailure('This message is too large to schedule.');
    }
    final request = http.Request('POST', url)
      ..headers.addAll({
        'Content-Type': 'application/json',
        'Authorization': buildNip98AuthHeader(
          method: 'POST',
          url: url.toString(),
          bodyBytes: bytes,
          nsec: config.nsec,
          pubkey: pubkey,
        ),
      })
      ..bodyBytes = bytes;
    final response = await _http.sendBounded(
      request,
      maxBytes: operation['action'] == 'list' ? 12 * 1024 * 1024 : 4096,
      timeout: const Duration(seconds: 10),
      call: null,
    );
    if (response.statusCode != 200) {
      throw ScheduledFailure(switch (response.statusCode) {
        400 || 422 => 'The relay refused this message or send time.',
        401 || 403 => 'This account cannot change scheduled messages.',
        404 => 'Scheduling is unavailable on this relay.',
        409 => 'This scheduled message changed. Refresh the list.',
        429 => 'The relay is busy. Try again shortly.',
        _ => 'The relay could not confirm this change. Try again.',
      }, code: response.statusCode);
    }
    return response;
  }
}

NostrEvent _checkedEvent(Object? raw, String? pubkey) {
  final encoded = jsonEncode(raw);
  if (utf8.encode(encoded).length > 32 * 1024) {
    throw const ScheduledFailure('This message is too large to schedule.');
  }
  final signed = verifiedNostrEventFromJson(encoded);
  final destinations = signed.tags.where((tag) => tag.firstOrNull == 'h');
  if (pubkey == null ||
      signed.pubkey != pubkey ||
      signed.kind != EventKind.streamMessage ||
      destinations.length != 1 ||
      destinations.single.length != 2 ||
      !_uuid.hasMatch(destinations.single[1])) {
    throw const FormatException(
      'Invalid scheduled message destination or author',
    );
  }
  return NostrEvent(
    id: signed.id,
    pubkey: signed.pubkey,
    createdAt: signed.createdAt,
    kind: signed.kind,
    content: signed.content,
    tags: List.unmodifiable(
      signed.tags.map((tag) => List<String>.unmodifiable(tag)),
    ),
    sig: signed.sig,
  );
}

List<ScheduledMessage> _checkedRows(Object? rows, String? pubkey) {
  if (rows is! List || rows.length > 356) {
    throw const FormatException('Invalid scheduled messages response');
  }
  final seen = <String>{};
  final messages = <ScheduledMessage>[];
  for (final row in rows) {
    if (row is! Map) throw const FormatException('Invalid scheduled message');
    final id = row['id'];
    final revision = row['revision'];
    final status = ScheduledStatus.values.asNameMap()[row['status']];
    if (id is! String ||
        !_uuid.hasMatch(id) ||
        !seen.add(id) ||
        revision is! int ||
        revision < 1 ||
        status == null) {
      throw const FormatException('Invalid scheduled message');
    }
    final event = _checkedEvent(row['event'], pubkey);
    if (row['send_at'] != event.createdAt) {
      throw const FormatException('Invalid scheduled message timestamp');
    }
    final error = row['error'];
    messages.add(
      ScheduledMessage(
        id,
        revision,
        event,
        status,
        error:
            error is String &&
                error.length <= 200 &&
                !RegExp(r'[\u0000-\u001f\u007f]').hasMatch(error)
            ? error
            : null,
      ),
    );
  }
  return List.unmodifiable(messages);
}

final scheduledRelayProvider = Provider<ScheduledRelay>((ref) {
  final config = ref.watch(relayConfigProvider);
  final relay = ScheduledRelay(
    config,
    ref.watch(myPubkeyProvider),
    ref.watch(relayInformationClientProvider),
    RelayHttpQueryClient(client: ref.watch(hostedHttpClientFactoryProvider)()),
    ref.watch(scheduledClockProvider),
    ref.watch(scheduledCodecProvider),
  );
  ref.onDispose(relay.close);
  return relay;
});

String _capabilityKey(ScheduledRelay relay) =>
    'scheduled_capability_v1:${relay.config.baseUrl}';

final scheduledCapabilityProvider = FutureProvider<bool>((ref) async {
  final relay = ref.watch(scheduledRelayProvider);
  final prefs = ref.watch(savedPrefsProvider);
  final supported = await relay.discover();
  if (ref.mounted) await prefs.setBool(_capabilityKey(relay), supported);
  return supported;
}, retry: (_, _) => null);

/// Relay discovery lasts for the selected identity and remembers the last
/// advertised capability when starting without a network connection.
final canScheduleMessagesProvider = Provider<bool>((ref) {
  final capability = ref.watch(scheduledCapabilityProvider).value;
  final relay = ref.watch(scheduledRelayProvider);
  if (relay.pubkey == null) return false;
  return capability ??
      ref.watch(savedPrefsProvider).getBool(_capabilityKey(relay)) ??
      false;
});

/// Reopening a draft must preserve every meaningful tag. Refuse older or
/// extension-specific payloads whose editing rules this client does not know.
void checkScheduledDraftPayload(NostrEvent event) {
  final supported = event.tags.every(
    (tag) => switch (tag.firstOrNull) {
      'h' => tag.length == 2,
      'e' =>
        tag.length == 4 &&
            const {'root', 'reply'}.contains(tag[3]) &&
            RegExp(r'^[0-9a-fA-F]{64}$').hasMatch(tag[1]),
      'p' || 'mention' =>
        tag.length == 2 && RegExp(r'^[0-9a-f]{64}$').hasMatch(tag[1]),
      'imeta' => tag.any((field) => field.startsWith('url ')),
      'emoji' => tag.length == 3,
      'broadcast' => tag.length == 2,
      _ => false,
    },
  );
  if (!supported || event.content.trim().isEmpty) {
    throw const ScheduledFailure(
      'This message uses metadata that mobile cannot preserve in an editable draft.',
    );
  }
}

/// Retain unchanged uploaded references and custom emoji after a text edit.
List<List<String>> retainedScheduledMedia(
  List<List<String>> tags,
  String text,
) => [
  for (final tag in tags)
    if (tag.firstOrNull == 'imeta' &&
        tag.any(
          (field) =>
              field.startsWith('url ') && text.contains(field.substring(4)),
        ))
      tag
    else if (tag.length == 3 &&
        tag[0] == 'emoji' &&
        text.contains(':${tag[1]}:'))
      tag,
];
