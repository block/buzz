import 'package:path_provider/path_provider.dart';
import 'features/channels/solo_queue_store.dart';
import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:package_info_plus/package_info_plus.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'app.dart';
import 'diagnostic_screens.dart';
import 'features/age_gate/age_signal_push_bootstrap.dart';
import 'features/agents/agents_page.dart';
import 'features/activity/activity_page.dart';
import 'features/channels/compose_bar.dart';
import 'shared/scheduled/scheduled_presentation.dart';
import 'features/invites/invite_join_provider.dart';
import 'shared/agents/agents_surface.dart';
import 'shared/diagnostics/diagnostic_member_binding.dart';
import 'shared/diagnostics/diagnostic_navigation_observer.dart';
import 'shared/diagnostics/diagnostic_reporter.dart';
import 'shared/diagnostics/diagnostic_startup.dart';
import 'shared/push/android_push_wake.dart';
import 'shared/push/push_bridge.dart';
import 'shared/relay/media_disk_cache.dart';
import 'shared/relay/relay_closed_policy.dart';
import 'shared/relay/relay_websocket.dart';
import 'shared/theme/theme_provider.dart';

void main() => runBuzzApp(const App());

/// Started by the Android push handler in a background engine, without UI,
/// to turn a push wake into notifications.
@pragma('vm:entry-point')
Future<void> androidPushWakeMain() => runAndroidPushWake();

Future<void> runBuzzApp(Widget app) async {
  WidgetsFlutterBinding.ensureInitialized();
  await runWithDiagnostics(
    destination: reportingDestination,
    app: (reporter) => _startApp(app, reporter),
  );
}

Future<void> _startApp(Widget app, DiagnosticReporter reporter) async {
  installBuzzPushMethodHandler();
  // Relay upgrades name the app version, so learn it before any socket opens.
  final userAgent = loadRelayUserAgent(
    () async => (await PackageInfo.fromPlatform()).version,
  );

  // Pre-load preferences so the first frame uses the saved theme/accent.
  final prefs = await SharedPreferences.getInstance();
  await userAgent;

  runApp(
    buildRootProviderScope(
      prefs: prefs,
      queueDirectory: await getApplicationSupportDirectory(),
      mediaCacheRoot: _mediaCacheRoot,
      reporter: reporter,
      child: app,
    ),
  );
}

/// Without a caches directory images still load, just not from disk.
Future<Directory?> _mediaCacheRoot() async {
  try {
    return await resolveMediaCacheRoot();
  } catch (error) {
    debugPrint('[MediaDiskCache] no caches directory: $error');
    return null;
  }
}

/// The app's root scope, shared with tests so its production wiring is
/// asserted rather than re-declared.
ProviderScope buildRootProviderScope({
  required SharedPreferences prefs,
  Directory? queueDirectory,
  required Widget child,
  Future<Directory?> Function()? mediaCacheRoot,
  DiagnosticReporter reporter = const NoopDiagnosticReporter(),
}) => ProviderScope(
  // A relay statement deadline cannot resolve on retry — the same expensive
  // query would re-run and hit the same limit. Return null (no retry) for
  // deadline errors and fall through to the default exponential backoff for
  // everything else.
  retry: relayProviderRetry,
  overrides: [
    openScheduledActivityProvider.overrideWithValue(openScheduledActivity),
    editScheduledMessageProvider.overrideWithValue(
      showScheduledMessageEditSheet,
    ),
    recoverScheduledDraftProvider.overrideWithValue(recoverScheduledDraft),
    agentCreationSurfaceProvider.overrideWithValue(
      (context, link) async => unawaited(showAgents(context, draft: link)),
    ),
    diagnosticReporterProvider.overrideWithValue(reporter),
    diagnosticScreenClassifierProvider.overrideWithValue(diagnosticScreenOf),
    savedPrefsProvider.overrideWithValue(prefs),
    if (queueDirectory != null)
      queueDatabasePath.overrideWithValue(
        '${queueDirectory.path}/solo-follow-ups.sqlite',
      ),
    if (mediaCacheRoot != null)
      mediaCacheRootProvider.overrideWith((ref) => mediaCacheRoot()),
    inviteJoinRecoveryProvider.overrideWith(
      (ref) =>
          (scope) => buildMobileInviteJoinRecovery(ref, scope),
    ),
  ],
  child: DiagnosticMemberBinding(child: AgeSignalPushBootstrap(child: child)),
);
