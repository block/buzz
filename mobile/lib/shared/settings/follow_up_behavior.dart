import 'package:hooks_riverpod/hooks_riverpod.dart';
import '../theme/theme_provider.dart';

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
