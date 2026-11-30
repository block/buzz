import 'dart:io';

import 'package:buzz/shared/push/shown_message_store.dart';
import 'package:crypto/crypto.dart';
import 'package:flutter_test/flutter_test.dart';

String _id(int n) => n.toRadixString(16).padLeft(64, '0');

void main() {
  late Directory directory;
  final now = DateTime.utc(2026, 11, 15, 12);
  ShownMessageStore open() =>
      DirectoryShownMessageStore(directory, now: () => now);

  setUp(() => directory = Directory.systemTemp.createTempSync('shown-'));
  tearDown(() => directory.deleteSync(recursive: true));

  test('of concurrent claims for one message exactly one wins', () async {
    final at = now.subtract(const Duration(minutes: 1));
    final results = await Future.wait([
      for (var i = 0; i < 20; i++) open().claim('community', _id(1), at),
    ]);
    expect(results.where((won) => won), hasLength(1));
  });

  test('claims for a future-dated message from clocks a second apart race '
      'to one winner', () async {
    final future = now.add(const Duration(hours: 1));
    final results = await Future.wait([
      for (var i = 0; i < 20; i++)
        DirectoryShownMessageStore(
          directory,
          now: () => now.add(Duration(seconds: i)),
        ).claim('community', _id(1), future),
    ]);
    expect(results.where((won) => won), hasLength(1));
  });

  test('a won claim whose bookkeeping fails is still shown, once', () async {
    // A directory where the watermark file belongs makes writing it fail, as
    // a full disk would, after the claim itself is won.
    final at = now.subtract(const Duration(minutes: 1));
    final seconds = (at.millisecondsSinceEpoch ~/ 1000).toString();
    final community = sha256.convert('community'.codeUnits).toString();
    Directory(
      '${directory.path}/$community/w-${seconds.padLeft(12, '0')}-${_id(1)}',
    ).createSync(recursive: true);

    expect(await open().claim('community', _id(1), at), isTrue);
    expect(await open().claim('community', _id(1), at), isFalse);
  });

  test('history is rejected, reordering and future dates are not', () async {
    final store = open();
    Future<bool> claim(int n, Duration age) =>
        store.claim('community', _id(n), now.subtract(age));

    expect(await claim(1, const Duration(minutes: 1)), isTrue);
    expect(await claim(1, const Duration(minutes: 1)), isFalse);
    // Handled out of order, within the window.
    expect(await claim(2, const Duration(minutes: 10)), isTrue);
    // Older than the window before the newest shown message.
    expect(await claim(3, const Duration(minutes: 30)), isFalse);
    // A message dated in the future is recorded as of now, so it can't hold
    // back later ones.
    expect(await claim(4, const Duration(days: -365)), isTrue);
    expect(await claim(5, const Duration(minutes: 1)), isTrue);
    expect((await store.newestShown('community'))?.at, now);
    // Communities don't share a record.
    expect((await store.newestShown('another'))?.at, isNull);
    expect(await open().claim('another', _id(1), now), isTrue);
  });

  test('a message pruned from the record is not claimed again', () async {
    final store = open();
    Future<bool> claim(int n, Duration age) =>
        store.claim('community', _id(n), now.subtract(age));

    expect(await claim(1, const Duration(minutes: 20)), isTrue);
    expect(await claim(2, const Duration(minutes: 1)), isTrue);
    // The first marker is now older than the window and has been deleted.
    expect(await claim(1, const Duration(minutes: 20)), isFalse);

    // A message dated in the future is kept as long as the fetch window can
    // still return it, not only as long as the present it was capped to.
    expect(await claim(6, const Duration(minutes: -10)), isTrue);
    final later = now.add(const Duration(minutes: 20));
    final afterwards = DirectoryShownMessageStore(directory, now: () => later);
    expect(
      await afterwards.claim(
        'community',
        _id(7),
        later.subtract(const Duration(minutes: 1)),
      ),
      isTrue,
    );
    expect(
      await afterwards.claim(
        'community',
        _id(6),
        now.add(const Duration(minutes: 10)),
      ),
      isFalse,
    );
  });

  group('baseline', () {
    test('is the newest time of a community with no record', () async {
      final store = open();
      final enrolled = now.subtract(const Duration(hours: 2));
      await store.recordBaseline('community', enrolled);
      expect((await store.newestShown('community'))?.at, enrolled);
      // Communities don't share a record.
      expect((await store.newestShown('another'))?.at, isNull);
    });

    test('is recorded as of now when dated in the future', () async {
      final store = open();
      await store.recordBaseline('community', now.add(const Duration(days: 1)));
      expect((await store.newestShown('community'))?.at, now);
    });

    test('changes nothing once a community has a record', () async {
      final store = open();
      final shown = now.subtract(const Duration(minutes: 30));
      expect(await store.claim('community', _id(1), shown), isTrue);

      await store.recordBaseline('community', now);
      expect((await store.newestShown('community'))?.at, shown);

      // Nor does enrolling again move an earlier baseline.
      final first = now.subtract(const Duration(hours: 3));
      await store.recordBaseline('another', first);
      await store.recordBaseline('another', now);
      expect((await store.newestShown('another'))?.at, first);
    });

    test('is passed by a later claim, and keeps the reorder window', () async {
      final store = open();
      await store.recordBaseline(
        'community',
        now.subtract(const Duration(hours: 2)),
      );
      expect(
        await store.claim(
          'community',
          _id(1),
          now.subtract(const Duration(minutes: 1)),
        ),
        isTrue,
      );
      expect(await store.newestShown('community'), (
        at: now.subtract(const Duration(minutes: 1)),
        baseline: false,
      ));
      // The baseline is old history now, so it no longer holds a message back.
      expect(
        await store.claim(
          'community',
          _id(2),
          now.subtract(const Duration(hours: 2)),
        ),
        isFalse,
      );
    });

    test('does not hold back a message sent after it', () async {
      final store = open();
      final enrolled = now.subtract(const Duration(hours: 2));
      await store.recordBaseline('community', enrolled);
      expect(
        await store.claim(
          'community',
          _id(1),
          enrolled.add(const Duration(minutes: 1)),
        ),
        isTrue,
      );
    });

    test('is reported until a message as new as it is shown', () async {
      final store = open();
      final enrolled = now.subtract(const Duration(hours: 2));
      await store.recordBaseline('community', enrolled);
      expect(await store.newestShown('community'), (
        at: enrolled,
        baseline: true,
      ));
      // A message from the same second counts as shown.
      expect(await store.claim('community', _id(1), enrolled), isTrue);
      expect(await store.newestShown('community'), (
        at: enrolled,
        baseline: false,
      ));
    });

    test(
      'restarts when push is turned back on, and keeps what was shown',
      () async {
        final store = open();
        final shown = now.subtract(const Duration(minutes: 1));
        await store.recordBaseline(
          'community',
          now.subtract(const Duration(days: 3)),
        );
        expect(await store.claim('community', _id(1), shown), isTrue);

        await store.recordBaseline('community', now, restart: true);
        expect(await store.newestShown('community'), (at: now, baseline: true));
        // Turned off and on again within the window, the message shown before
        // is still not shown again.
        expect(await store.claim('community', _id(1), shown), isFalse);
        // A restart dated in the future is recorded as of now.
        await store.recordBaseline(
          'community',
          now.add(const Duration(days: 1)),
          restart: true,
        );
        expect((await store.newestShown('community'))?.at, now);
      },
    );

    test('written while the clock ran fast is dropped once it is corrected, '
        'and keeps what was shown', () async {
      final shown = now.subtract(const Duration(minutes: 5));
      expect(await open().claim('community', _id(1), shown), isTrue);
      final fast = now.add(const Duration(minutes: 40));
      await DirectoryShownMessageStore(
        directory,
        now: () => fast,
      ).recordBaseline('community', fast, restart: true);

      final store = open();
      expect(await store.newestShown('community'), (
        at: shown,
        baseline: false,
      ));
      expect(
        await store.claim(
          'community',
          _id(2),
          now.subtract(const Duration(minutes: 1)),
        ),
        isTrue,
      );
      expect(await store.claim('community', _id(1), shown), isFalse);
      // Once real time passes where it was, it doesn't come back.
      final later = DirectoryShownMessageStore(
        directory,
        now: () => fast.add(const Duration(minutes: 10)),
      );
      expect(await later.newestShown('community'), (
        at: now.subtract(const Duration(minutes: 1)),
        baseline: false,
      ));
    });

    group(
      'restarted while the clock ran a few seconds fast, then corrected',
      () {
        Future<void> restartAhead() =>
            DirectoryShownMessageStore(
              directory,
              now: () => now.add(const Duration(seconds: 3)),
            ).recordBaseline(
              'community',
              now.add(const Duration(seconds: 3)),
              restart: true,
            );

        test('does not bring back the earlier baseline', () async {
          await open().recordBaseline(
            'community',
            now.subtract(const Duration(days: 2)),
          );
          await restartAhead();
          expect(await open().newestShown('community'), isNull);
        });

        test('falls back to what was shown', () async {
          final shown = now.subtract(const Duration(days: 2, minutes: 5));
          expect(await open().claim('community', _id(1), shown), isTrue);
          await open().recordBaseline(
            'community',
            now.subtract(const Duration(days: 2)),
            restart: true,
          );
          await restartAhead();
          expect(await open().newestShown('community'), (
            at: shown,
            baseline: false,
          ));
        });
      },
    );

    test('concurrent with claims never loses a claim or the record', () async {
      final enrolled = now.subtract(const Duration(hours: 2));
      final shown = now.subtract(const Duration(minutes: 1));
      final results = await Future.wait([
        for (var i = 0; i < 10; i++)
          open().recordBaseline('community', enrolled).then((_) => true),
        for (var i = 0; i < 10; i++) open().claim('community', _id(1), shown),
      ]);
      // Of the claims for one message, exactly one wins.
      expect(results.skip(10).where((won) => won), hasLength(1));
      // The record is never behind the message that was shown.
      expect(
        (await open().newestShown('community'))!.at.isBefore(shown),
        isFalse,
      );
    });
  });
}
