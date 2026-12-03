import '../../shared/messages/message_action.dart';
import 'dart:async';
import 'solo_queue_store.dart';
import 'queued_event_journal.dart';
import '../../shared/relay/nostr_models.dart';

import 'package:flutter/material.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/settings/follow_up_behavior.dart';
import 'package:flutter_hooks/flutter_hooks.dart';

import 'agent_activity/observer_models.dart';
import 'compose_bar.dart';
import 'composer_send_origin.dart';
import 'queued_follow_up_row.dart';
import 'agent_activity/observer_subscription.dart';

typedef _Row = Map<String, dynamic>;

class SoloFollowUps extends HookConsumerWidget {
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
    VoidCallback? removeEmptyEdit,
  ])
  composer;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final store = ref.watch(soloQueueStore(scope));
    useListenable(store);
    final view = useMemoized(() => _QueueView(context, ref, store, this), [
      store,
    ]);
    useEffect(() => view.dispose, [view]);
    view.update(this);
    return view.build(context);
  }
}

class _QueueView {
  _QueueView(this.context, this.ref, this.store, this.widget) {
    store.views.add(this);
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted && store.views.length > 1 && editing != null) store.changed();
    });
    if (rows.isNotEmpty) {
      holdForActivity(typingGrace);
    } else if (store.path != null) {
      unawaited(
        store.ready.then((_) {
          if (mounted && rows.isNotEmpty && lastActivity == (0, 0)) {
            holdForActivity(typingGrace);
          }
        }, onError: (Object _) {}),
      );
    }
  }
  final BuildContext context;
  final WidgetRef ref;
  final SoloQueueStore store;
  SoloFollowUps widget;
  bool get mounted => context.mounted;
  void setState(VoidCallback change) {
    change();
    store.changed();
  }

  List<_Row> get rows => store.rows;
  final surfaceKeys = <_Row, GlobalKey>{};
  GlobalKey rowKey(_Row row) => surfaceKeys.putIfAbsent(row, GlobalKey.new);
  _Row? departing;
  bool inserted = false;
  bool get sending => store.delivering != null;
  Timer? activityLease;
  (int, int) lastActivity = (0, 0);

  // ACP normally sends a heartbeat every ten seconds. Allow a missed beat.
  static const heartbeatGrace = Duration(seconds: 25);
  static const typingGrace = Duration(seconds: 8);

  void holdForActivity(Duration duration) {
    activityLease?.cancel();
    if (!ref.read(followUpBehavior) && rows.isEmpty) return;
    activityLease = Timer(duration, () {
      if (mounted) setState(() => activityLease = null);
    });
  }

  void dispose() {
    store.views.remove(this);
    if (store.views.isNotEmpty) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (store.views.isNotEmpty) store.changed();
      });
    }
    activityLease?.cancel();
  }

  _Row? get editing => store.editing;
  set editing(_Row? value) => store.editing = value;
  String? get error => store.error;
  set error(String? value) => store.error = value;

  void update(SoloFollowUps next) {
    final oldWidget = widget;
    widget = next;
    if (widget.agent != oldWidget.agent ||
        (!oldWidget.connected && widget.connected)) {
      lastActivity = (0, 0);
      holdForActivity(typingGrace);
    }
  }

  _Row? get nextForAgent =>
      rows.where((row) => row['agent'] == widget.agent).firstOrNull;

  void scheduleDelivery() {
    if (rows.isEmpty || sending) return;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      final next = nextForAgent;
      if (!mounted ||
          ModalRoute.of(context)?.isCurrent == false ||
          sending ||
          next == null ||
          next['unconfirmed'] == true ||
          error != null ||
          widget.busy ||
          !widget.connected ||
          (next['sending'] == true && next['signed'] == null) ||
          activityLease != null) {
        return;
      }
      unawaited(deliver(next, automatic: true));
    });
  }

  Future<void> save() {
    store.changed();
    return store.save();
  }

  Map<String, dynamic> draftFields(String content) {
    final draft = ComposerSendOrigin.draft;
    if (draft == null || !content.startsWith(draft.wireText)) return {};
    return {
      'editText': draft.text + content.substring(draft.wireText.length),
      'bindings': draft.bindings,
    };
  }

  Future<void> submit(
    SoloFollowUps destination,
    String content,
    List<String> mentions, {
    List<List<String>> mediaTags = const [],
  }) async {
    if (ref.read(followUpBehavior)) await store.ready;
    if (!ref.read(followUpBehavior) ||
        (!(destination.agent == widget.agent
                ? widget.busy
                : destination.busy) &&
            activityLease == null &&
            !rows.any((r) => r['agent'] == destination.agent)) ||
        destination.agent == null) {
      if (destination.agent != null &&
          (mentions.isEmpty || mentions.contains(destination.agent))) {
        holdForActivity(typingGrace);
      }
      await destination.send(content, mentions, mediaTags: mediaTags);
      return;
    }
    final row = <String, dynamic>{
      ...draftFields(content),
      'text': content,
      'mentions': mentions,
      'media': mediaTags,
      'agent': destination.agent,
    };
    setState(() => rows.add(row));
    try {
      await save();
    } catch (_) {
      rows.remove(row);
      store.changed();
      rethrow;
    }
  }

  Future<void> deliver(_Row row, {bool automatic = false}) async {
    if (sending || !rows.contains(row) || !widget.connected) return;
    if ((row['mentions'] as List).isEmpty && widget.agent != row['agent']) {
      setState(
        () => error = 'Select the original agent to send this follow-up.',
      );
      return;
    }
    setState(() {
      store.delivering = row;
      departing = row;
      inserted = false;
      error = null;
    });
    try {
      final key = rowKey(row);
      final origin = ComposerSendOrigin.capture(key);
      final animate =
          origin != null && !MediaQuery.disableAnimationsOf(context);
      await Future.wait([
        save(),
        if (animate) Future<void>.delayed(QueuedFollowUpRow.transitionDuration),
      ]);
      if (!mounted ||
          ((row['mentions'] as List).isEmpty && widget.agent != row['agent']) ||
          (automatic &&
              (widget.busy ||
                  activityLease != null ||
                  widget.agent != row['agent']))) {
        return;
      }
      final journal = QueuedEventJournal(
        row['signed'] == null || (!automatic && row['unconfirmed'] == true)
            ? null
            : NostrEvent.fromJson(row['signed'] as Map<String, dynamic>),
        (event) async {
          // Save the exact transmitted body and presentation atomically with
          // its signature. Retry (including after downgrade or a profile
          // rename) must not expand the original slash command again.
          row['text'] = event.content;
          row['media'] = [
            for (final tag in row['media'] as List)
              if (tag is! List ||
                  tag.isEmpty ||
                  tag.first != messageTreatmentTag)
                tag,
            for (final tag in event.tags)
              if (tag.isNotEmpty && tag.first == messageTreatmentTag) tag,
          ];
          row['signed'] = event.toJson();
          row.remove('unconfirmed');
          await save();
        },
      );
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
          () => journal.run(
            () => widget.send(
              row['text'] as String,
              mentions,
              mediaTags: [
                for (final tag in row['media'] as List)
                  (tag as List).cast<String>(),
              ],
            ),
          ),
        ),
      );
      final index = rows.indexOf(row);
      rows.remove(row);
      try {
        await save();
      } catch (_) {
        rows.insert(index, row);
        rethrow;
      }
    } on QueuedDeliveryUnconfirmed {
      row['unconfirmed'] = true;
      await save();
    } catch (_) {
      error = 'Couldn’t send follow-up. Tap Send now to retry.';
    } finally {
      store.delivering = null;
      departing = null;
      store.changed();
    }
  }

  Future<void> saveEdit(
    String content,
    List<String> mentions, {
    List<List<String>> mediaTags = const [],
  }) async {
    final row = editing;
    if (row == null) return;
    final immediate =
        !ref.read(followUpBehavior) ||
        (!widget.busy && activityLease == null && nextForAgent == null);
    final replacement = <String, dynamic>{
      ...draftFields(content),
      'text': content,
      'mentions': mentions,
      'media': [
        for (final raw in row['media'] as List)
          if (raw is List &&
              raw.isNotEmpty &&
              raw.first == 'imeta' &&
              raw.whereType<String>().any(
                (field) =>
                    field.startsWith('url ') &&
                    content.contains('](${field.substring(4)})'),
              ))
            raw,
        ...mediaTags,
      ],
      'agent': row['agent'],
    };
    // Commit both sides of the edit in one index update.
    rows.add(replacement);
    final submittedDraft = ComposerSendOrigin.draft;
    if (submittedDraft == null || submittedDraft.text == row['text']) {
      editing = null;
    }
    try {
      await save();
    } catch (_) {
      rows.remove(replacement);
      editing ??= row;
      store.changed();
      rethrow;
    }
    if (immediate &&
        mounted &&
        widget.agent == replacement['agent'] &&
        rows.contains(replacement)) {
      await deliver(replacement);
    }
  }

  Widget build(BuildContext context) {
    final observeActivity = ref.watch(followUpBehavior) || rows.isNotEmpty;
    if (!observeActivity) {
      activityLease?.cancel();
      activityLease = null;
    }
    final activity = observeActivity
        ? ref.watch(
            observerRelayProvider.select((state) {
              var started = 0;
              var finished = 0;
              for (final frame
                  in state.framesByAgent[widget.agent] ??
                      const <ObserverFrame>[]) {
                if (frame.channelId != widget.channelId) continue;
                final time =
                    DateTime.tryParse(
                      frame.timestamp,
                    )?.millisecondsSinceEpoch ??
                    0;
                if ((frame.kind == 'turn_started' ||
                        frame.kind == 'turn_liveness') &&
                    time > started) {
                  started = time;
                }
                if (frame.kind == 'turn_completed' && time > finished) {
                  finished = time;
                }
              }
              return (started, finished);
            }),
          )
        : (0, 0);
    if (activity != lastActivity) {
      lastActivity = activity;
      if (activity.$1 > activity.$2) {
        holdForActivity(heartbeatGrace);
      } else if (activity.$2 > 0) {
        activityLease?.cancel();
        activityLease = null;
      }
    }
    surfaceKeys.removeWhere((row, _) => !rows.contains(row));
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
                        surfaceKey: rowKey(row),
                        departing: identical(departing, row),
                        text: (row['text'] as String).isEmpty
                            ? 'Attachment'
                            : row['text'] as String,
                        sendAgain: row['unconfirmed'] == true,
                        status: row['unconfirmed'] == true
                            ? 'Possibly sent. Check the chat before sending again.'
                            : (row['sending'] == true ||
                                      row['signed'] != null) &&
                                  !identical(departing, row)
                            ? 'Check the chat before retrying'
                            : null,
                        edit:
                            sending ||
                                editing != null ||
                                row['signed'] != null ||
                                row['sending'] == true
                            ? null
                            : () async {
                                setState(() {
                                  rows.remove(row);
                                  editing = {
                                    ...row,
                                    'text': row['editText'] ?? row['text'],
                                  };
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
    final destination = widget;
    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        if (rows.isEmpty && error != null) Text(error!),
        Flexible(
          flex: editing == null ? 1 : 0,
          child: Offstage(
            offstage: editing != null,
            child: widget.composer(
              (content, mentions, {mediaTags = const []}) =>
                  submit(destination, content, mentions, mediaTags: mediaTags),
              null,
              editing == null ? queue : null,
            ),
          ),
        ),
        if (editing case final row?
            when identical(store.views.lastOrNull, this))
          Flexible(
            child: widget.composer(
              saveEdit,
              row['text'] as String,
              queue,
              (value) {
                if (identical(editing, row) && row['text'] != value) {
                  row['text'] = value;
                  unawaited(
                    save().catchError((Object _) {
                      store.error =
                          'Couldn’t save this edit. Keep this chat open and retry.';
                      store.changed();
                    }),
                  );
                }
              },
              () async {
                if (!identical(editing, row) ||
                    (row['text'] as String).trim().isNotEmpty) {
                  return;
                }
                editing = null;
                try {
                  await save();
                } catch (_) {
                  editing ??= row;
                  error = 'Couldn’t remove queued message. Try again.';
                  store.changed();
                }
              },
            ),
          ),
      ],
    );
  }
}
