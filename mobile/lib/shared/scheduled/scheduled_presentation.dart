import 'package:flutter/cupertino.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../drafts/compose_drafts_provider.dart';
import '../reminders/reminder_time_presets.dart';
import '../theme/theme.dart';
import '../widgets/buzz_toast.dart';
import '../widgets/modal_presentation.dart';
import 'scheduled_relay.dart';

/// Activity and channel composition supply each other's route at app assembly.
final openScheduledActivityProvider = Provider<void Function(BuildContext)>(
  (_) => (_) {},
);

final editScheduledMessageProvider =
    Provider<
      Future<void> Function(BuildContext, ScheduledMessage, ScheduledRelay)
    >((_) => (_, _, _) async {});

final recoverScheduledDraftProvider =
    Provider<
      Future<ComposeDraft> Function(WidgetRef, ScheduledMessage, ScheduledRelay)
    >(
      (_) =>
          (_, _, _) async =>
              throw const ScheduledFailure('Draft recovery is unavailable.'),
    );

String scheduledTimeLabel(BuildContext context, DateTime time) {
  final localizations = MaterialLocalizations.of(context);
  final zone = time.timeZoneName;
  return '${localizations.formatMediumDate(time)} · '
      '${localizations.formatTimeOfDay(TimeOfDay.fromDateTime(time), alwaysUse24HourFormat: MediaQuery.alwaysUse24HourFormatOf(context))} $zone';
}

Future<int?> pickScheduledTime(
  BuildContext context, {
  required DateTime Function() now,
  DateTime? existing,
}) => showBuzzModalBottomSheet<int>(
  context: context,
  title: existing == null ? 'Schedule message' : 'Change send time',
  showDragHandle: true,
  builder: (sheet) => Material(
    type: MaterialType.transparency,
    child: SafeArea(
      child: SingleChildScrollView(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Padding(
              padding: const EdgeInsets.all(Grid.xs),
              child: const Text('Times use your local time zone.'),
            ),
            for (final preset in reminderTimePresets)
              ListTile(
                title: Text(preset.label),
                onTap: () => Navigator.of(sheet).pop(preset.getTimestamp()),
              ),
            ListTile(
              title: const Text('Pick a date & time'),
              onTap: () async {
                final time = await _pickCustomTime(sheet, now(), existing);
                if (time != null && sheet.mounted) {
                  Navigator.of(sheet).pop(time.millisecondsSinceEpoch ~/ 1000);
                }
              },
            ),
          ],
        ),
      ),
    ),
  ),
);

Future<DateTime?> _pickCustomTime(
  BuildContext context,
  DateTime now,
  DateTime? existing,
) async {
  final minimum = now.add(const Duration(minutes: 1));
  final maximum = now.add(scheduledWindow);
  final initial =
      existing != null &&
          existing.isAfter(minimum) &&
          existing.isBefore(maximum)
      ? existing
      : minimum;
  DateTime candidate;
  if (Theme.of(context).platform == TargetPlatform.iOS) {
    final selected = await showBuzzModalBottomSheet<DateTime>(
      context: context,
      title: 'Pick a date & time',
      builder: (sheet) => HookBuilder(
        builder: (context) {
          final value = useState(initial);
          return SafeArea(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                SizedBox(
                  height: 200,
                  child: CupertinoDatePicker(
                    mode: CupertinoDatePickerMode.dateAndTime,
                    initialDateTime: initial,
                    minimumDate: now,
                    maximumDate: maximum,
                    use24hFormat: MediaQuery.alwaysUse24HourFormatOf(context),
                    onDateTimeChanged: (time) => value.value = time,
                  ),
                ),
                Text(scheduledTimeLabel(context, value.value)),
                TextButton(
                  onPressed: () => Navigator.of(sheet).pop(value.value),
                  child: const Text('Use this time'),
                ),
              ],
            ),
          );
        },
      ),
    );
    if (selected == null) return null;
    candidate = selected;
  } else {
    final date = await showDatePicker(
      context: context,
      initialDate: initial,
      firstDate: now,
      lastDate: maximum,
    );
    if (date == null || !context.mounted) return null;
    final time = await showTimePicker(
      context: context,
      initialTime: TimeOfDay.fromDateTime(initial),
    );
    if (time == null || !context.mounted) return null;
    candidate = DateTime(
      date.year,
      date.month,
      date.day,
      time.hour,
      time.minute,
    );
    if (candidate.hour != time.hour || candidate.minute != time.minute) {
      showBuzzToast(
        context,
        'That local time does not exist.',
        kind: ToastKind.error,
      );
      return null;
    }
  }
  if (!context.mounted) return null;
  final wall = DateTime.utc(
    candidate.year,
    candidate.month,
    candidate.day,
    candidate.hour,
    candidate.minute,
  );
  final times =
      <DateTime>{
            for (final day in [-1, 0, 1])
              wall
                  .subtract(candidate.add(Duration(days: day)).timeZoneOffset)
                  .toLocal(),
          }
          .where(
            (time) =>
                time.year == candidate.year &&
                time.month == candidate.month &&
                time.day == candidate.day &&
                time.hour == candidate.hour &&
                time.minute == candidate.minute &&
                time.isAfter(now) &&
                !time.isAfter(maximum),
          )
          .toList()
        ..sort();
  if (times.isEmpty) {
    showBuzzToast(
      context,
      'Choose a future time within 120 days.',
      kind: ToastKind.error,
    );
    return null;
  }
  if (times.length == 1) return times.single;
  return showBuzzDialog<DateTime>(
    context: context,
    builder: (dialog) => AlertDialog(
      title: const Text('This local time occurs twice'),
      actions: [
        for (final time in times)
          TextButton(
            onPressed: () => Navigator.of(dialog).pop(time),
            child: Text(
              '${scheduledTimeLabel(dialog, time)} (UTC${time.timeZoneOffset.isNegative ? '' : '+'}${time.timeZoneOffset.toString().split('.').first})',
            ),
          ),
      ],
    ),
  );
}
