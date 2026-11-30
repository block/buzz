import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/theme/theme_provider.dart';
import '../../shared/me/me_sync.dart';
import '../../shared/crypto/nip44.dart';
import 'agent_activity/observer_models.dart';
import 'compose_bar.dart';
import 'composer_send_origin.dart';
import 'queued_follow_up_row.dart';
import 'agent_activity/observer_subscription.dart';

final followUpBehavior = NotifierProvider<FollowUpBehavior, bool>(
  FollowUpBehavior.new,
);

class FollowUpBehavior extends Notifier<bool> {
  @override
  bool build() =>
      ref.watch(savedPrefsProvider).getBool('solo-queue-follow-ups') ?? false;

  Future<void> setQueued(bool queued) async {
    state = queued;
    await ref.read(savedPrefsProvider).setBool('solo-queue-follow-ups', queued);
  }
}

typedef _Row = Map<String, dynamic>;

class SoloFollowUps extends ConsumerStatefulWidget {
  const SoloFollowUps({
    super.key,
    required this.scope,
    required this.agent,
    required this.busy,
    required this.connected,
    required this.channelId,
    required this.send,
    required this.composer,
  });
  final String scope;
  final String? agent;
  final bool busy, connected;
  final String channelId;
  final ComposeBarOnSend send;
  final Widget Function(
    ComposeBarOnSend, [
    String? editText,
    Widget? queue,
    ValueChanged<String>? onEditChanged,
  ])
  composer;

  @override
  ConsumerState<SoloFollowUps> createState() => _SoloFollowUpsState();
}

class _SoloFollowUpsState extends ConsumerState<SoloFollowUps> {
  late List<_Row> rows;
  _Row? departing;
  bool inserted = false;
  bool get sending => departing != null;
  Timer? activityLease;
  (int, int) lastActivity = (0, 0);

  // ACP normally sends a heartbeat every ten seconds. Allow a missed beat.
  static const heartbeatGrace = Duration(seconds: 25);
  static const typingGrace = Duration(seconds: 8);

  void holdForActivity(Duration duration) {
    activityLease?.cancel();
    activityLease = Timer(duration, () {
      if (mounted) setState(() => activityLease = null);
    });
  }

  @override
  void dispose() {
    activityLease?.cancel();
    super.dispose();
  }

  _Row? editing;
  String? error;
  String get storageKey => 'solo-follow-ups.v1.${widget.scope}';

  @override
  void initState() {
    super.initState();
    final stored = ref.read(savedPrefsProvider).getString(storageKey);
    final decoded = stored == null
        ? []
        : jsonDecode(nip44Decrypt(ref.read(meSyncProvider).key, stored));
    rows = ((decoded is List ? decoded : decoded['rows']) as List).cast<_Row>();
    editing = decoded is Map ? decoded['draft'] as _Row? : null;
    if (rows.isNotEmpty) holdForActivity(typingGrace);
  }

  @override
  void didUpdateWidget(SoloFollowUps oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.agent != oldWidget.agent ||
        (!oldWidget.connected && widget.connected)) {
      lastActivity = (0, 0);
      holdForActivity(typingGrace);
    }
    scheduleDelivery();
  }

  void scheduleDelivery() {
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted ||
          sending ||
          rows.isEmpty ||
          error != null ||
          widget.busy ||
          !widget.connected ||
          widget.agent != rows.first['agent'] ||
          rows.first['sending'] == true ||
          activityLease != null) {
        return;
      }
      unawaited(deliver(rows.first));
    });
  }

  Future<void> save() async {
    final prefs = ref.read(savedPrefsProvider);
    final stored = rows.isEmpty && editing == null
        ? await prefs.remove(storageKey)
        : await prefs.setString(
            storageKey,
            nip44Encrypt(
              ref.read(meSyncProvider).key,
              jsonEncode({'rows': rows, 'draft': editing}),
            ),
          );
    if (!stored) throw StateError('Could not save queued follow-ups.');
  }

  Future<void> submit(
    String content,
    List<String> mentions, {
    List<List<String>> mediaTags = const [],
  }) async {
    if (!ref.read(followUpBehavior) ||
        (!widget.busy && activityLease == null && rows.isEmpty) ||
        widget.agent == null) {
      if (widget.agent != null &&
          (mentions.isEmpty || mentions.contains(widget.agent))) {
        holdForActivity(typingGrace);
      }
      await widget.send(content, mentions, mediaTags: mediaTags);
      return;
    }
    final row = <String, dynamic>{
      'text': content,
      'mentions': mentions,
      'media': mediaTags,
      'agent': widget.agent,
    };
    setState(() => rows.add(row));
    try {
      await save();
    } catch (_) {
      if (mounted) setState(() => rows.remove(row));
      rethrow;
    }
  }

  Future<void> deliver(_Row row) async {
    if (sending || !widget.connected) return;
    setState(() {
      departing = row;
      inserted = false;
      error = null;
    });
    try {
      row['sending'] = true;
      final key = GlobalObjectKey(row);
      final origin = ComposerSendOrigin.capture(key);
      final animate =
          origin != null && !MediaQuery.disableAnimationsOf(context);
      await Future.wait([
        save(),
        if (animate) Future<void>.delayed(QueuedFollowUpRow.transitionDuration),
      ]);
      if (!mounted) return;
      final mentions = (row['mentions'] as List).cast<String>();
      if (mentions.isEmpty || mentions.contains(widget.agent)) {
        holdForActivity(typingGrace);
      }
      await ComposerSendOrigin.run(
        origin,
        () => ComposerSendOrigin.uponLocalInsertion(
          () {
            if (mounted) setState(() => inserted = true);
          },
          () => widget.send(
            row['text'] as String,
            mentions.isEmpty ? [row['agent'] as String] : mentions,
            mediaTags: [
              for (final tag in row['media'] as List)
                (tag as List).cast<String>(),
            ],
          ),
        ),
      );
      if (!mounted) return;
      setState(() => rows.remove(row));
      await save();
    } catch (_) {
      if (mounted) {
        setState(
          () => error = 'Couldn’t send follow-up. Tap Send now to retry.',
        );
      }
    } finally {
      if (mounted) setState(() => departing = null);
    }
  }

  Future<void> saveEdit(
    String content,
    List<String> mentions, {
    List<List<String>> mediaTags = const [],
  }) async {
    final row = editing;
    if (row == null) return;
    final recipients = {
      ...(row['mentions'] as List).cast<String>(),
      ...mentions,
    }.toList();
    final tags = [
      for (final tag in row['media'] as List) (tag as List).cast<String>(),
      ...mediaTags,
    ];
    await submit(content, recipients, mediaTags: tags);
    if (!mounted) return;
    setState(() => editing = null);
    await save();
  }

  @override
  Widget build(BuildContext context) {
    final activity = ref.watch(
      observerRelayProvider.select((state) {
        var started = 0;
        var finished = 0;
        for (final frame
            in state.framesByAgent[widget.agent] ?? const <ObserverFrame>[]) {
          if (frame.channelId != widget.channelId) continue;
          final time =
              DateTime.tryParse(frame.timestamp)?.millisecondsSinceEpoch ?? 0;
          if ((frame.kind == 'turn_started' || frame.kind == 'turn_liveness') &&
              time > started) {
            started = time;
          }
          if (frame.kind == 'turn_completed' && time > finished) {
            finished = time;
          }
        }
        return (started, finished);
      }),
    );
    if (activity != lastActivity) {
      lastActivity = activity;
      if (activity.$1 > activity.$2) {
        holdForActivity(heartbeatGrace);
      } else if (activity.$2 > 0) {
        activityLease?.cancel();
        activityLease = null;
      }
    }
    scheduleDelivery();
    final queue = rows.isEmpty
        ? null
        : Semantics(
            label: 'Queued follow-ups',
            container: true,
            explicitChildNodes: true,
            child: ConstrainedBox(
              constraints: BoxConstraints(
                maxHeight: MediaQuery.sizeOf(context).height * .35,
              ),
              child: ListView(
                primary: false,
                physics: const ClampingScrollPhysics(),
                shrinkWrap: true,
                padding: EdgeInsets.zero,
                children: [
                  if (error != null)
                    Text(
                      error!,
                      style: TextStyle(
                        color: Theme.of(context).colorScheme.error,
                      ),
                    ),
                  for (final row in rows)
                    if (!identical(departing, row) || !inserted)
                      QueuedFollowUpRow(
                        key: ObjectKey(row),
                        surfaceKey: GlobalObjectKey(row),
                        departing: identical(departing, row),
                        text: (row['text'] as String).isEmpty
                            ? 'Attachment'
                            : row['text'] as String,
                        status:
                            row['sending'] == true && !identical(departing, row)
                            ? 'Check the chat before retrying'
                            : null,
                        edit: sending || editing != null
                            ? null
                            : () async {
                                setState(() {
                                  rows.remove(row);
                                  editing = row;
                                  error = null;
                                });
                                await save();
                              },
                        remove: sending
                            ? null
                            : () async {
                                setState(() {
                                  rows.remove(row);
                                  error = null;
                                });
                                await save();
                                scheduleDelivery();
                              },
                        send: sending || !widget.connected
                            ? null
                            : () => deliver(row),
                      ),
                ],
              ),
            ),
          );
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Offstage(
          offstage: editing != null,
          child: widget.composer(submit, null, editing == null ? queue : null),
        ),
        if (editing case final row?)
          widget.composer(saveEdit, row['text'] as String, queue, (value) {
            if (identical(editing, row) && row['text'] != value) {
              row['text'] = value;
              unawaited(save());
            }
          }),
      ],
    );
  }
}
