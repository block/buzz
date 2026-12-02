import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:flutter/foundation.dart' show listEquals, setEquals;
import 'package:flutter/widgets.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:uuid/uuid.dart';

import '../drafts/compose_drafts_provider.dart';
import '../relay/app_lifecycle_provider.dart';
import '../relay/nostr_models.dart';
import '../relay/relay_provider.dart';
import '../relay/thread_reference.dart';
import '../theme/theme_provider.dart';
import 'scheduled_relay.dart';

typedef ScheduledComposeSnapshot = ({
  String text,
  List<ComposeDraftMention> mentions,
});

class ScheduledOperation {
  const ScheduledOperation({
    required this.id,
    required this.action,
    required this.event,
    this.revision,
    this.source,
    this.composer,
    this.draft,
    this.cancelled = false,
    this.refused = false,
    this.conflicted = false,
  });

  final String id;
  final String action;
  final NostrEvent event;
  final int? revision;
  final ComposeDraft? source;
  final ScheduledComposeSnapshot? composer;
  final ComposeDraft? draft;
  final bool cancelled;
  final bool refused;
  final bool conflicted;
  bool get mayChooseNewTime => refused && !conflicted && action != 'cancel';

  Map<String, dynamic> get request => {
    'action': action,
    'id': id,
    if (revision != null) 'revision': revision,
    if (action != 'cancel') 'event': event.toJson(),
  };

  Map<String, dynamic> toJson() => {
    ...request,
    'event': event.toJson(),
    if (source != null) 'source': source!.toJson(),
    if (composer case final snapshot?)
      'composer': {
        'text': snapshot.text,
        'mentions': [for (final mention in snapshot.mentions) mention.toJson()],
      },
    if (draft != null) 'draft': draft!.toJson(),
    if (cancelled) 'cancelled': true,
    if (refused) 'refused': true,
    if (conflicted) 'conflicted': true,
  };

  String get draftKey => composeDraftKey(
    event.getTagValue('h')!,
    threadHeadId: parseThreadReference(event.tags).parentId,
  );

  bool reservesComposer(
    String key,
    String text,
    List<ComposeDraftMention> mentions,
  ) =>
      action == 'create' &&
      !refused &&
      draftKey == key &&
      (composer?.text ?? source?.text ?? '') == text &&
      listEquals(composer?.mentions ?? source?.mentions ?? const [], mentions);

  String get transferId => '$id:$revision';

  ScheduledOperation settled({
    bool? cancelled,
    bool? refused,
    bool? conflicted,
  }) => ScheduledOperation(
    id: id,
    action: action,
    event: event,
    revision: revision,
    source: source,
    composer: composer,
    draft: draft,
    cancelled: cancelled ?? this.cancelled,
    refused: refused ?? this.refused,
    conflicted: conflicted ?? this.conflicted,
  );

  factory ScheduledOperation.read(Object? json, ScheduledRelay relay) {
    if (json is! Map) throw const FormatException('Invalid scheduling journal');
    final action = json['action'];
    final id = json['id'];
    final revision = json['revision'];
    if (id is! String ||
        !isScheduledId(id) ||
        !const {'create', 'update', 'cancel'}.contains(action) ||
        (action == 'create'
            ? revision != null
            : revision is! int || revision < 1)) {
      throw const FormatException('Invalid scheduling operation');
    }
    final event = relay.checkedEvent(json['event']);
    final draft = ComposeDraft.fromJson(json['draft']);
    final entry = ScheduledOperation(
      id: id,
      action: action as String,
      event: event,
      revision: revision as int?,
      source: ComposeDraft.fromJson(json['source']),
      composer: _readComposer(json['composer']),
      draft: draft,
      cancelled: json['cancelled'] == true,
      refused: json['refused'] == true,
      conflicted: json['conflicted'] == true,
    );
    if (draft != null &&
        (action != 'cancel' ||
            draft.key != entry.draftKey ||
            jsonEncode(draft.scheduledEvent?.toJson()) !=
                jsonEncode(event.toJson()))) {
      throw const FormatException('Invalid draft transfer');
    }
    return entry;
  }
  static ScheduledComposeSnapshot? _readComposer(Object? raw) {
    if (raw == null) return null;
    if (raw is! Map || raw['text'] is! String || raw['mentions'] is! List) {
      throw const FormatException('Invalid submitted composer snapshot');
    }
    final text = raw['text'] as String;
    final mentions = <ComposeDraftMention>[];
    for (final item in raw['mentions'] as List) {
      final mention = ComposeDraftMention.fromJson(item, text);
      if (mention == null) {
        throw const FormatException('Invalid submitted mention binding');
      }
      mentions.add(mention);
    }
    return (text: text, mentions: List.unmodifiable(mentions));
  }
}

typedef ScheduledQueue = ({
  List<ScheduledMessage>? messages,
  Map<String, ScheduledOperation> pending,
  bool refreshing,
  bool cacheOnly,
  bool writing,
  bool readFailed,
  bool journalFailed,
});

final scheduledQueueProvider =
    NotifierProvider<ScheduledQueueNotifier, ScheduledQueue>(
      ScheduledQueueNotifier.new,
    );

class ScheduledQueueNotifier extends Notifier<ScheduledQueue> {
  late ScheduledRelay _relay;
  late SharedPreferences _prefs;
  late String _key;
  bool _cacheStarted = false;
  Object? _generation;
  Future<void>? _reading;
  Timer? _timer;
  int _readFailures = 0;
  int _dueChecks = 0;
  Set<String> _overdue = const {};
  int _visible = 0;
  final _confirmations = <String, bool Function()>{};

  @override
  ScheduledQueue build() {
    _relay = ref.watch(scheduledRelayProvider);
    _prefs = ref.watch(savedPrefsProvider);
    _key = 'scheduled_operations_v1:${_relay.config.baseUrl}:${_relay.pubkey}';
    _generation = Object();
    _reading = null;
    _cacheStarted = false;
    _readFailures = 0;
    _dueChecks = 0;
    _overdue = const {};
    _visible = 0;
    ref.onDispose(() {
      _generation = null;
      _confirmations.clear();
      _timer?.cancel();
    });
    ref.listen(appForegroundProvider, (_, foreground) {
      if (!foreground) {
        _timer?.cancel();
      } else if (_visible > 0) {
        // Resume is a fleet-wide event after a relay/network outage.
        _timer?.cancel();
        _timer = Timer(
          Duration(milliseconds: 250 + Random().nextInt(1750)),
          refresh,
        );
      }
    });
    Map<String, ScheduledOperation> pending = const {};
    var journalFailed = false;
    try {
      final stored = _prefs.getString(_key);
      if (stored != null) {
        final rows = jsonDecode(stored);
        if (rows is! List || rows.length > 16) {
          throw const FormatException('Invalid scheduling journal');
        }
        pending = Map.unmodifiable({
          for (final row in rows)
            if (ScheduledOperation.read(row, _relay) case final operation)
              operation.id: operation,
        });
      }
    } catch (_) {
      journalFailed = true;
    }
    return (
      messages: null,
      pending: pending,
      refreshing: false,
      cacheOnly: false,
      writing: false,
      readFailed: false,
      journalFailed: journalFailed,
    );
  }

  void _change({
    List<ScheduledMessage>? messages,
    Map<String, ScheduledOperation>? pending,
    bool? refreshing,
    bool? cacheOnly,
    bool? writing,
    bool? readFailed,
  }) => state = (
    messages: messages ?? state.messages,
    pending: pending ?? state.pending,
    refreshing: refreshing ?? state.refreshing,
    cacheOnly: cacheOnly ?? state.cacheOnly,
    writing: writing ?? state.writing,
    readFailed: readFailed ?? state.readFailed,
    journalFailed: state.journalFailed,
  );

  bool _current(Object? generation) =>
      generation != null &&
      identical(generation, _generation) &&
      ref.mounted &&
      _relay.config.isSameCommunity(ref.read(relayConfigProvider));

  void _check(Object? generation) {
    if (!_current(generation)) {
      throw const ScheduledFailure('The active community changed.');
    }
  }

  /// Holds background refresh only while a consumer is visible.
  VoidCallback show() {
    final generation = _generation;
    _visible++;
    if (!_cacheStarted && state.messages == null) {
      _cacheStarted = true;
      final cached = _prefs.getString('$_key:cache');
      if (cached != null && cached.length <= scheduledCacheBytes) {
        unawaited(_loadCache(generation, _relay, cached));
      }
    }
    if (_visible == 1 && ref.read(appForegroundProvider)) unawaited(refresh());
    return () {
      if (_current(generation) && --_visible == 0) _timer?.cancel();
    };
  }

  Future<void> _loadCache(
    Object? generation,
    ScheduledRelay relay,
    String cached,
  ) async {
    try {
      final rows = await relay.decodeCache(cached);
      if (_current(generation) && state.messages == null) {
        _change(messages: rows, cacheOnly: true);
      }
    } catch (_) {
      // This cache is disposable. The relay read will replace it.
    }
  }

  Future<void> refresh() {
    if (_reading case final reading?) return reading;
    final generation = _generation;
    final relay = _relay;
    _change(refreshing: true);
    return _reading = _read(generation, relay);
  }

  Future<void> _read(Object? generation, ScheduledRelay relay) async {
    try {
      final items = await relay.list();
      if (_current(generation)) {
        _readFailures = 0;
        _change(messages: items, readFailed: false, cacheOnly: false);
        await _cache(items, generation, relay);
      }
    } catch (_) {
      if (_current(generation)) {
        _readFailures = min(_readFailures + 1, 5);
        _change(readFailed: true);
      }
    } finally {
      if (_current(generation)) {
        _reading = null;
        _change(refreshing: false);
        _armRefresh();
      }
    }
  }

  Future<void> _cache(
    List<ScheduledMessage> items,
    Object? generation,
    ScheduledRelay relay,
  ) async {
    try {
      final encoded = await relay.encodeCache(items);
      if (!_current(generation)) return;
      final key = '$_key:cache';
      if (_prefs.getString(key) != encoded) {
        await _prefs.setString(key, encoded);
      }
    } catch (_) {
      // The last authoritative snapshot stays available for this session.
    }
  }

  void _armRefresh() {
    _timer?.cancel();
    if (_visible == 0 || !ref.read(appForegroundProvider)) return;
    final now = _relay.now();
    var seconds = _readFailures == 0 ? 900 : 15 * (1 << _readFailures);
    if (_readFailures == 0) {
      final overdue = <String>{};
      for (final item in state.messages ?? const <ScheduledMessage>[]) {
        if (item.status != ScheduledStatus.scheduled) continue;
        if (item.time.isAfter(now)) {
          seconds = min(
            seconds,
            max(3, item.time.difference(now).inSeconds + 3),
          );
        } else {
          overdue.add('${item.id}:${item.revision}');
        }
      }
      if (!setEquals(overdue, _overdue)) {
        _overdue = overdue;
        _dueChecks = 0;
      }
      if (overdue.isNotEmpty && _dueChecks < 3) {
        final overdueDelay = 10 * (1 << _dueChecks);
        if (overdueDelay < seconds) {
          seconds = overdueDelay;
          _dueChecks++;
        }
      }
    }
    _timer = Timer(Duration(seconds: seconds + Random().nextInt(6)), refresh);
  }

  Future<void> create({
    required String text,
    required List<List<String>> tags,
    required int seconds,
    ComposeDraft? source,
    ScheduledComposeSnapshot? composer,
    bool Function()? onConfirmed,
  }) => _start(
    ScheduledOperation(
      id: const Uuid().v4(),
      action: 'create',
      event: _relay.sign(text, tags, seconds),
      source: source,
      composer: composer,
    ),
    onConfirmed: onConfirmed,
  );

  Future<void> update(
    ScheduledMessage row, {
    required int seconds,
    String? text,
    List<List<String>>? tags,
  }) => _start(
    ScheduledOperation(
      id: row.id,
      action: 'update',
      revision: row.revision,
      event: _relay.sign(
        text ?? row.event.content,
        tags ?? row.event.tags,
        seconds,
      ),
    ),
  );

  Future<void> cancel(ScheduledMessage row, {ComposeDraft? draft}) {
    if (draft != null &&
        ref.read(composeDraftsProvider.notifier).draftFor(draft.key) != null) {
      throw const ScheduledFailure(
        'A draft already exists for this conversation.',
      );
    }
    return _start(
      ScheduledOperation(
        id: row.id,
        action: 'cancel',
        revision: row.revision,
        event: row.event,
        draft: draft,
      ),
    );
  }

  Future<void> _start(ScheduledOperation op, {bool Function()? onConfirmed}) {
    if (state.pending.length >= 16 ||
        state.pending.containsKey(op.id) ||
        (op.action == 'create' &&
            state.pending.values.any(
              (p) =>
                  p.action == 'create' &&
                  p.draftKey == op.draftKey &&
                  !p.refused,
            ))) {
      throw const ScheduledFailure(
        'Resolve the pending change in Scheduled first.',
      );
    }
    return _run(op, prepare: true, onConfirmed: onConfirmed);
  }

  Future<void> retry(String id) {
    final operation = state.pending[id];
    return operation == null ? Future.value() : _run(operation);
  }

  Future<void> retryAt(String id, int seconds) {
    final previous = state.pending[id];
    if (previous == null || !previous.mayChooseNewTime) {
      throw const ScheduledFailure(
        'Refresh Scheduled before changing this message.',
      );
    }
    return _run(
      ScheduledOperation(
        id: previous.id,
        action: previous.action,
        revision: previous.revision,
        source: previous.source,
        composer: previous.composer,
        event: _relay.sign(
          previous.event.content,
          previous.event.tags,
          seconds,
        ),
      ),
      prepare: true,
    );
  }

  Future<void> dismissRefused(String id) async {
    if (state.writing || state.pending[id]?.refused != true) return;
    final generation = _generation;
    _change(writing: true);
    try {
      await _store(generation, {...state.pending}..remove(id));
      _confirmations.remove(id);
    } finally {
      if (_current(generation)) _change(writing: false);
    }
  }

  Future<void> _store(
    Object? generation,
    Map<String, ScheduledOperation> pending,
  ) async {
    _check(generation);
    if (!await _prefs.setString(_key, jsonEncode(pending.values.toList()))) {
      throw const ScheduledFailure('Couldn’t save this change on this device.');
    }
    _check(generation);
    _change(pending: Map.unmodifiable(pending));
  }

  Future<void> _run(
    ScheduledOperation op, {
    bool prepare = false,
    bool Function()? onConfirmed,
  }) async {
    if (state.writing || state.journalFailed || op.refused) {
      throw const ScheduledFailure(
        'Resolve the pending change in Scheduled first.',
      );
    }
    final generation = _generation;
    final relay = _relay;
    final drafts = ref.read(composeDraftsProvider.notifier);
    _change(writing: true);
    try {
      if (prepare) {
        await _store(generation, {...state.pending, op.id: op});
        if (onConfirmed != null) _confirmations[op.id] = onConfirmed;
        if (op.draft != null && !drafts.canPromoteScheduled(op.draft!)) {
          await _store(generation, {...state.pending}..remove(op.id));
          throw const ScheduledFailure(
            'A draft already exists or the draft store is full.',
          );
        }
      }
      if (!op.cancelled) {
        try {
          final result = await relay.request(op.request);
          _check(generation);
          if (result['accepted'] != true) {
            throw const ScheduledFailure(
              'The relay could not confirm this change.',
            );
          }
        } on ScheduledFailure catch (error) {
          _check(generation);
          var sameEventAdmitted = false;
          if (op.action != 'cancel' &&
              const {400, 413, 422}.contains(error.code)) {
            await _store(generation, {
              ...state.pending,
              op.id: op.settled(refused: true),
            });
          }
          if (error.code == 409) {
            final inFlight = _reading;
            if (inFlight != null) await inFlight;
            _check(generation);
            await refresh();
            _check(generation);
            final row = state.messages
                ?.where((row) => row.id == op.id)
                .firstOrNull;
            sameEventAdmitted =
                op.action == 'create' &&
                !state.readFailed &&
                state.messages?.any((item) => item.event.id == op.event.id) ==
                    true;
            if (!sameEventAdmitted && !state.readFailed && row != null) {
              if (op.action == 'cancel' && row.status == ScheduledStatus.sent) {
                await _store(generation, {...state.pending}..remove(op.id));
                throw const ScheduledFailure('This message was sent.');
              }
              if (row.revision > (op.revision ?? 0)) {
                if (op.action == 'cancel' && op.draft == null) {
                  await _store(generation, {...state.pending}..remove(op.id));
                } else {
                  // Keep the reviewed snapshot available after a remote
                  // revision wins. Only the new row may be mutated.
                  await _store(generation, {
                    ...state.pending,
                    op.id: op.settled(refused: true, conflicted: true),
                  });
                }
              }
            }
          }
          if (!sameEventAdmitted) rethrow;
        }
      }
      if (op.draft case final draft?) {
        if (!op.cancelled) {
          await _store(generation, {
            ...state.pending,
            op.id: op.settled(cancelled: true),
          });
        }
        final promotion = await drafts.promoteScheduled(draft, op.transferId);
        if (promotion != ScheduledPromotion.saved) {
          throw ScheduledFailure(switch (promotion) {
            ScheduledPromotion.occupied =>
              'The schedule was cancelled. This message is saved here until its draft slot is free.',
            _ =>
              'The schedule was cancelled. Couldn’t save the draft to this device. Try again.',
          });
        }
      }
      final retireSource = _confirmations[op.id]?.call() ?? true;
      if (op.source case final source?) {
        final stored = retireSource
            ? await drafts.retireScheduledSource(source)
            : await drafts.keepScheduledSource(source);
        if (!stored) {
          throw const ScheduledFailure(
            'Scheduled. Draft cleanup needs a retry.',
          );
        }
      }
      _check(generation);
      await _store(generation, {...state.pending}..remove(op.id));
      _confirmations.remove(op.id);
      // The write and receipt are already durable. A failed removal leaves
      // a harmless receipt which a later ordinary draft write can remove.
      if (op.draft != null && _current(generation)) {
        await drafts.retireScheduledTransfer(op.transferId);
      }
    } finally {
      if (_current(generation)) {
        _change(writing: false);
        if (_visible > 0) {
          // A pre-write read can finish after the acknowledgement. Let it
          // settle and fetch once more so it cannot hide the confirmed row.
          final inFlight = _reading;
          if (inFlight != null) await inFlight;
          if (_current(generation) && _visible > 0) unawaited(refresh());
        }
      }
    }
  }
}
