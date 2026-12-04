import 'dart:async';
import 'dart:collection';
import 'dart:io';

import 'package:buzz/features/settings/settings_page.dart';
import 'package:buzz/hosted_app_gate.dart';
import 'package:buzz/onboarding_app_entry.dart';
import 'package:buzz/shared/auth/auth.dart';
import 'package:buzz/shared/channels/saved_message_store.dart';
import 'package:buzz/shared/crypto/event_signing.dart';
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/hosted/account_identity_store.dart';
import 'package:buzz/shared/hosted/hosted_environment.dart';
import 'package:buzz/shared/hosted/hosted_flow_provider.dart';
import 'package:buzz/shared/outbox/text_outbox_store.dart';
import 'package:buzz/shared/relay/nostr_models.dart';
import 'package:buzz/shared/relay/relay_session.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:package_info_plus/package_info_plus.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../../helpers/hosted_communities_fixture.dart';

/// Runs in every build. A public build also signs out of Builderlab:
/// `--dart-define=BUZZ_DISTRIBUTION=public`
/// `--dart-define=BUZZ_BUILDERLAB_URL=https://app.builderlab.xyz`
/// `--dart-define=BUZZ_BUILDERLAB_RELAYS=communities.buzz.xyz`
void main() {
  testWidgets(
    'Sign out removes every community but keeps each key on this device',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(390, 1600);
      addTearDown(tester.view.reset);
      SharedPreferences.setMockInitialValues({});
      PackageInfo.setMockInitialValues(
        appName: 'Buzz',
        packageName: 'xyz.block.buzz',
        version: '0.16.0',
        buildNumber: '1',
        buildSignature: '',
      );
      final prefs = await SharedPreferences.getInstance();
      // Neither key is exported or backed up anywhere.
      final activeKeys = nostr.Keys.generate();
      final otherKeys = nostr.Keys.generate();
      final active = Community.create(
        name: 'Active',
        relayUrl: 'wss://active.example.org',
        nsec: activeKeys.nsec,
      );
      final other = Community.create(
        name: 'Other',
        relayUrl: 'wss://other.example.org',
        nsec: otherKeys.nsec,
      );
      // Records whether the outbox was fenced when each key was copied.
      final fencedAtKeyCopy = <bool>[];
      late TextOutboxStore outbox;
      FlutterSecureStorage.setMockInitialValues(
        _ObservedWrites((key) {
          if (key.startsWith('${AccountIdentityStore.storageKey}_pairing_')) {
            fencedAtKeyCopy.add(outbox.isRetiring(active.id));
          }
        }),
      );
      final storage = CommunityStorage();
      await storage.save(active);
      await storage.save(other);
      await storage.saveActiveId(active.id);
      // Deleting saved messages needs real async time, which also lets these
      // app streams subscribe.
      final messenger = tester.binding.defaultBinaryMessenger;
      for (final name in [
        'com.llfbandit.app_links/events',
        'dev.fluttercommunity.plus/connectivity_status',
      ]) {
        final channel = EventChannel(name);
        messenger.setMockStreamHandler(
          channel,
          MockStreamHandler.inline(onListen: (_, _) {}),
        );
        addTearDown(() => messenger.setMockStreamHandler(channel, null));
      }
      // Both accounts have saved messages from an earlier launch.
      final savedRoot = (await tester.runAsync(
        () => Directory.systemTemp.createTemp('saved_root'),
      ))!;
      addTearDown(() => savedRoot.delete(recursive: true));
      final savedMessages = Directory('${savedRoot.path}/saved_messages');
      await tester.runAsync(() async {
        final launch = SavedMessageStore(
          root: () async => savedRoot,
          diagnostics: const NoopDiagnosticReporter(),
        );
        for (final (community, keys) in [
          (active, activeKeys),
          (other, otherKeys),
        ]) {
          final scope = (communityId: community.id, pubkey: keys.public);
          final ticket = launch.capture(scope, _savedPage);
          await launch.save(ticket, [
            _savedMessage(keys.secret),
          ], relayAuthor: null);
          expect(
            await launch.read(launch.capture(scope, _savedPage)),
            hasLength(1),
          );
        }
      });
      expect(savedMessages.listSync(), isNotEmpty);

      HostedCommunitiesFixture? hosted;
      final accountStorage = _AccountStorage();
      if (HostedEnvironment.enabled) {
        hosted = HostedCommunitiesFixture();
        // A later launch whose session restore hasn't succeeded yet: the
        // session is saved but not in memory.
        await hosted.initialize(
          accountStorage: accountStorage,
          coldAccount: true,
        );
        addTearDown(hosted.dispose);
        await hosted.flow.leave();
        hosted.unavailable = true;
        await expectLater(hosted.account.restore(), throwsA(anything));
        expect(hosted.account.account, isNull);
      }
      // Hosted setup must never cover Settings while it signs out.
      final pushes = _Pushes();
      // The Builderlab session must be gone before the Sign in landing can
      // show it or be interrupted by its end.
      final sessionAtRemoval = <bool>[];
      final removed = <String>[];
      // Every community is fenced before the first key is copied, so no
      // queued send can start while sign-out runs.
      final fencedAtRemoval = <bool>[];
      late SavedMessageStore cache;
      late SavedMessageTicket signOutInFlight;
      // Revocations stay in flight until the landing has been checked.
      final revocations = Completer<void>();
      addTearDown(() {
        if (!revocations.isCompleted) revocations.complete();
      });

      await tester.pumpWidget(
        ProviderScope(
          overrides: [
            savedPrefsProvider.overrideWithValue(prefs),
            communityStorageProvider.overrideWithValue(storage),
            communitySnapshotWriterProvider.overrideWithValue((_) async {}),
            communityPushLeaseRevocationEnqueuerProvider.overrideWithValue((
              community,
            ) async {
              removed.add(community.id);
              sessionAtRemoval.add(hosted?.account.account != null);
              fencedAtRemoval.add(
                outbox.isRetiring(active.id) && outbox.isRetiring(other.id),
              );
              if (community.id == active.id) {
                signOutInFlight = cache.capture((
                  communityId: active.id,
                  pubkey: activeKeys.public,
                ), _savedPage);
              }
              return true;
            }),
            communityPushLeaseRevocationTriggerProvider.overrideWithValue(
              () => revocations.future,
            ),
            relaySessionProvider.overrideWith(_OfflineSession.new),
            savedMessageRootProvider.overrideWith((ref) async => savedRoot),
            if (hosted != null)
              hostedFlowProvider.overrideWithValue(hosted.flow),
          ],
          child: MaterialApp(
            theme: AppTheme.light(),
            navigatorObservers: [pushes],
            home: const _Root(),
          ),
        ),
      );
      await tester.pumpAndSettle();
      final container = ProviderScope.containerOf(
        tester.element(find.byType(_Root)),
      );
      cache = container.read(savedMessageStoreProvider);
      outbox = container.read(textOutboxStoreProvider);
      await tester.tap(find.text('Open Settings'));
      await tester.pumpAndSettle();

      // Cancelling keeps everything.
      await tester.tap(find.byKey(const Key('settings-sign-out')));
      await tester.pumpAndSettle();
      expect(find.text('Sign out?'), findsOneWidget);
      await tester.tap(find.text('Cancel'));
      await tester.pumpAndSettle();
      expect(await storage.loadAll(), hasLength(2));
      expect(savedMessages.listSync(), isNotEmpty);

      Future<void> confirmSignOut() async {
        await tester.tap(find.byKey(const Key('settings-sign-out')));
        await tester.pumpAndSettle();
        pushes.count = 0;
        await tester.tap(find.widgetWithText(FilledButton, 'Sign out'));
      }

      // Each failure keeps every community and shows its error in Settings.
      Future<void> signOutFails() async {
        await confirmSignOut();
        await tester.pumpAndSettle();
        expect(pushes.count, 0);
        expect(find.byType(SettingsPage), findsOneWidget);
        expect(find.textContaining('Failed to sign out'), findsOneWidget);
        expect(await storage.loadAll(), hasLength(2));
        expect(removed, isEmpty);
        ScaffoldMessenger.of(
          tester.element(find.byKey(const Key('settings-sign-out'))),
        ).removeCurrentSnackBar();
        await tester.pumpAndSettle();
      }

      if (hosted != null) {
        // The saved session can't be deleted, though it isn't restored yet.
        accountStorage.failing = true;
        await signOutFails();
        hosted.unavailable = false;
        expect(await hosted.account.restore(), isNotNull);
        // Nor once it is.
        await signOutFails();
        expect(hosted.account.account, isNotNull);
        accountStorage.failing = false;
        // A pending browser sign-in can't be forgotten.
        hosted.browser.clearIntentError = PlatformException(code: 'keychain');
        await signOutFails();
        expect(hosted.account.account, isNotNull);
        hosted.browser.clearIntentError = null;
      }

      // A session check still pending must not hold up signing out, nor
      // restore the session when it finishes afterwards.
      final heldCheck = Completer<void>();
      Future<Object?>? pendingRestore;
      if (hosted != null) {
        hosted.beforeMe = () => heldCheck.future;
        pendingRestore = hosted.account.restore().then<Object?>(
          (restored) => restored,
          onError: (Object error) => error,
        );
        await tester.pump();
      }
      addTearDown(() {
        if (!heldCheck.isCompleted) heldCheck.complete();
      });

      await confirmSignOut();
      // Saved messages are deleted on a real worker isolate before each
      // community's credentials.
      for (
        var i = 0;
        i < 100 && find.byType(SettingsPage).evaluate().isNotEmpty;
        i++
      ) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 10)),
        );
        await tester.pump();
      }
      // The landing animates, so it never settles.
      await _pumpFor(tester);

      expect(pushes.count, 0);
      expect(await storage.loadAll(), isEmpty);
      expect(find.byType(SettingsPage), findsNothing);
      expect(find.byType(OnboardingAppEntry), findsOneWidget);
      expect(find.textContaining('Signed in as'), findsNothing);
      // The active community goes last, so nothing switches to the other.
      expect(removed, [other.id, active.id]);
      expect(fencedAtKeyCopy, [true, true]);
      expect(fencedAtRemoval, [true, true]);
      expect(outbox.isRetiring(active.id), isFalse);
      await tester.runAsync(
        () => cache.save(signOutInFlight, [
          _savedMessage(activeKeys.secret),
        ], relayAuthor: null),
      );
      // Even a refresh started during sign-out cannot recreate the database.
      expect(savedMessages.listSync(), isEmpty);
      final saved = await AccountIdentityStore().identities();
      expect(
        saved.map((identity) => identity.pubkey),
        containsAll([activeKeys.public, otherKeys.public]),
      );
      if (hosted != null) {
        expect(sessionAtRemoval, everyElement(isFalse));
        expect(hosted.account.account, isNull);
        heldCheck.complete();
        expect(await pendingRestore, isNull);
        expect(hosted.account.account, isNull);
        expect(await hosted.account.restore(), isNull);
      }
      // Revocations finishing later change nothing on the landing.
      revocations.complete();
      await _pumpFor(tester);
      expect(find.byType(OnboardingAppEntry), findsOneWidget);
      expect(find.textContaining('Signed in as'), findsNothing);
      expect(hosted?.account.account, isNull);
      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox.shrink());
      await _pumpFor(tester);
    },
  );
}

const _savedPage = (channelId: 'saved-channel', rootId: '');

NostrEvent _savedMessage(String secret) => NostrEvent.fromJson(
  signNostrEvent(
    kind: EventKind.streamMessage,
    content: 'saved message',
    secretKey: secret,
    createdAt: 1700000000,
    tags: [
      ['h', _savedPage.channelId],
    ],
  ).toMap(),
);

Future<void> _pumpFor(WidgetTester tester) async {
  for (var i = 0; i < 20; i++) {
    await tester.pump(const Duration(milliseconds: 100));
  }
}

/// Fails to delete the Builderlab session while [failing], as an unavailable
/// Keychain would.
class _AccountStorage extends FlutterSecureStorage {
  bool failing = false;

  @override
  Future<void> delete({
    required String key,
    AppleOptions? iOptions,
    AndroidOptions? aOptions,
    LinuxOptions? lOptions,
    WebOptions? webOptions,
    AppleOptions? mOptions,
    WindowsOptions? wOptions,
  }) {
    if (failing && key.startsWith('buzz_hosted_session_')) {
      throw PlatformException(code: 'keychain', message: 'unavailable');
    }
    return super.delete(key: key);
  }
}

/// Secure storage contents that report each written key.
class _ObservedWrites extends MapBase<String, String> {
  _ObservedWrites(this.onWrite);

  final void Function(String key) onWrite;
  final _values = <String, String>{};

  @override
  String? operator [](Object? key) => _values[key];

  @override
  void operator []=(String key, String value) {
    onWrite(key);
    _values[key] = value;
  }

  @override
  void clear() => _values.clear();

  @override
  Iterable<String> get keys => _values.keys;

  @override
  String? remove(Object? key) => _values.remove(key);
}

/// Swaps in the Sign in landing once the device is signed out, as the app does.
class _Root extends ConsumerWidget {
  const _Root();

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final status = ref.watch(authProvider).value?.status;
    if (status == null) return const SizedBox.shrink();
    if (status != AuthStatus.authenticated) return const OnboardingAppEntry();
    return HostedAppGate(
      authenticated: true,
      child: Scaffold(
        body: TextButton(
          onPressed: () => Navigator.of(context).push(
            MaterialPageRoute<void>(
              builder: (_) => SettingsPage(
                profileHeader: const SizedBox.shrink(),
                identityRecoveryPageBuilder: (_) => const SizedBox.shrink(),
              ),
            ),
          ),
          child: const Text('Open Settings'),
        ),
      ),
    );
  }
}

/// The relay boundary: nothing connects.
class _OfflineSession extends RelaySessionNotifier {
  @override
  SessionState build() =>
      const SessionState(status: SessionStatus.disconnected);
}

/// Counts routes pushed since [count] was last reset.
class _Pushes extends NavigatorObserver {
  int count = 0;

  @override
  void didPush(Route<dynamic> route, Route<dynamic>? previousRoute) => count++;
}
