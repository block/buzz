part of 'channel_sections_manager.dart';

extension WorkspaceFilingSync on ChannelSectionsManager {
  void setFilingSupport(bool supported) {
    supportsFiling = supported;
    _onChanged();
    _resumeFilings();
  }

  Set<String> get pendingFilings => _pending.keys.toSet();

  String get _pendingKey => 'workspace-filings:$pubkey:$relayUrl';

  Map<String, dynamic> get _pending {
    final encrypted = _prefs.getString(_pendingKey);
    return encrypted == null
        ? {}
        : Map<String, dynamic>.from(
            jsonDecode(_crypto.decrypt(encrypted)) as Map,
          );
  }

  // Successive managers may share the same preferences during reconnect.
  // Serialize the read-modify-write and restore the cache after disk failure.
  static Future<void> _journal = Future.value();

  Future<void> _updatePending(
    void Function(Map<String, dynamic>) edit, {
    bool Function()? current,
  }) {
    final update = _journal.then((_) async {
      if (_disposed) throw StateError('Your community changed.');
      if (current?.call() == false) return;
      final moves = _pending;
      edit(moves);
      try {
        final saved = moves.isEmpty
            ? await _prefs.remove(_pendingKey)
            : await _prefs.setString(
                _pendingKey,
                _crypto.encrypt(jsonEncode(moves)),
              );
        if (!saved) {
          throw StateError(
            'Couldn’t save this workspace choice on your phone.',
          );
        }
      } catch (_) {
        await _prefs.reload();
        rethrow;
      }
      if (!_disposed) _onChanged();
    });
    _journal = update.catchError((Object _) {});
    return update;
  }

  void _resumeFilings({String? freshToken}) {
    if (_disposed || !_remoteEnabled || _workspace == null || !supportsFiling) {
      return;
    }
    _filingRetry?.cancel();
    int? earliest;
    final now = currentUnixSeconds();
    for (final entry in _pending.entries) {
      final due = entry.value['retryAt'] as int? ?? 0;
      if (due > now) {
        earliest = earliest == null ? due : min(earliest, due);
        continue;
      }
      final token = entry.value['token'] as String;
      if (!_backgroundFilings.add(token)) continue;
      unawaited(
        _submitPending(
              entry.key,
              entry.value['target'] as String?,
              token,
              recovering: token != freshToken,
            )
            .catchError((Object error) {
              debugPrint('[Workspace] $error');
            })
            .whenComplete(() => _backgroundFilings.remove(token)),
      );
    }
    if (earliest != null) {
      _filingRetry = Timer(Duration(seconds: earliest - now), _resumeFilings);
    }
  }

  Future<void> enqueueFiling(String id, String target) async {
    final token = _uuid.v4();
    await _rememberFiling(id, target, null, token);
    _resumeFilings(freshToken: token);
  }

  Future<void> _rememberFiling(
    String id,
    String? target,
    String? previous,
    String token,
  ) {
    if (_disposed || !_servesThisCommunity) {
      throw StateError('Your community changed.');
    }
    filingErrors.remove(id);
    return _updatePending(
      (moves) =>
          moves[id] = {'target': target, 'previous': previous, 'token': token},
    );
  }

  Future<void> fileSoloChat(String id, String? target, String? previous) async {
    if (!supportsFiling) {
      throw StateError('Workspace changes are unavailable on this relay.');
    }
    final token = _uuid.v4();
    await _rememberFiling(id, target, previous, token);
    await _submitPending(id, target, token);
  }

  Future<void> _submitPending(
    String id,
    String? target,
    String token, {
    bool recovering = false,
  }) {
    final next = _filing.then((_) async {
      await _journal;
      bool active() {
        if (_disposed || !supportsFiling || !_servesThisCommunity) return false;
        final moves = _pending;
        return moves.containsKey(id) &&
            moves[id]['token'] == token &&
            moves[id]['target'] == target;
      }

      if (!active()) return;
      if ((_pending[id]['retryAt'] as int? ?? 0) > currentUnixSeconds()) return;
      try {
        await _saveFiling(id, target, active, recovering: recovering);
      } catch (error) {
        if (!active()) rethrow;
        final failures = (_pending[id]['failures'] as int? ?? 0) + 1;
        final transient =
            error is TimeoutException ||
            error is SignedEventUnacknowledged ||
            error is SocketException ||
            error is http.ClientException ||
            (error is RelayException &&
                (error.statusCode >= 500 || error.statusCode == 429));
        if (transient && failures < 4) {
          await _updatePending((moves) {
            moves[id]['failures'] = failures;
            moves[id]['retryAt'] =
                currentUnixSeconds() + (30 << (failures - 1));
          }, current: active);
          _resumeFilings();
        } else {
          filingErrors[id] =
              'Workspace change failed. Choose a workspace to retry.';
          await _updatePending((moves) => moves.remove(id), current: active);
        }
        rethrow;
      }
      await _updatePending((moves) => moves.remove(id), current: active);
    });
    _filing = next.catchError((Object _) {});
    return next;
  }

  Future<void> _saveFiling(
    String id,
    String? target,
    bool Function() active, {
    required bool recovering,
  }) async {
    final session = _relaySession!;
    final community = Uri.parse(relayUrl).origin;
    Future<NostrEvent?> head(String coordinate) async {
      final events = await session.queryRelay([
        NostrFilter(
          kinds: const [EventKind.readState],
          authors: [pubkey],
          tags: {
            '#d': [coordinate],
          },
          limit: 1,
          extensions: const {'consistency': 'strong'},
        ),
      ]);
      if (!active()) throw StateError('Workspace change expired.');
      if (events.isEmpty) return null;
      final event = events.single;
      if (event.getTagValue('d') != coordinate ||
          !isAuthenticReadStateEvent(event, viewer: pubkey)) {
        throw StateError('Could not verify your saved workspaces.');
      }
      return event;
    }

    final intent = _pending[id] as Map;
    if (!intent.containsKey('previous')) throw WorkspaceFilingConflict();
    final previous = intent['previous'] as String?;
    var uncertainRevision = intent['revision'] as String?;
    var conflict = recovering || uncertainRevision != null;
    for (var attempt = 0; attempt < 3; attempt++) {
      if (conflict) {
        conflict = false;
        final latest = await head(workspaceCoordinate);
        if (latest == null) {
          throw StateError('Workspace layout is unavailable.');
        }
        _mergeWorkspace(latest);
        if (_workspaceEventId != latest.id) throw WorkspaceFilingConflict();
      }

      final importsLegacy = _workspace!.importsLegacy;
      final legacy = !importsLegacy
          ? <NostrEvent?>[null, null]
          : await Future.wait([
              head('channel-sections'),
              head(MeGroups.coordinate(community)),
            ]);
      bool legacyCurrent() {
        if (!importsLegacy) return true;
        final observed = latestSolo?.call();
        final solo = legacy.last;
        final team = legacy.first;
        final teamNewer =
            _lastRemoteEventId != null &&
            (team == null ||
                _lastRemoteCreatedAt > team.createdAt ||
                (_lastRemoteCreatedAt == team.createdAt &&
                    _lastRemoteEventId!.compareTo(team.id) < 0));
        return !teamNewer &&
            (observed == null ||
                (solo != null &&
                    (observed.createdAt < solo.createdAt ||
                        (observed.createdAt == solo.createdAt &&
                            observed.id.compareTo(solo.id) >= 0))));
      }

      if (!legacyCurrent()) continue;
      final team = legacy.first == null
          ? const ChannelSectionStore()
          : ChannelSectionStore.fromJson(
              jsonDecode(_crypto.decrypt(legacy.first!.content))
                  as Map<String, dynamic>,
            );
      final solo = legacy.last == null
          ? const MeGroups()
          : MeGroups.decode(_crypto.decrypt(legacy.last!.content), community);
      final revision = _workspaceEventId;
      final placement = effectiveWorkspaceLayout(
        unified: _workspace,
        team: team,
        solo: solo,
      ).assignments[id];
      if (placement == target) return;
      if (placement != previous ||
          (uncertainRevision != null && uncertainRevision != revision)) {
        throw WorkspaceFilingConflict();
      }
      final payload = workspaceFilingPayload(
        _workspacePlaintext!,
        id,
        target,
        team,
        solo,
      );
      if (!active()) return;
      // A reconnect may dispose this manager before the socket returns its ACK.
      await _updatePending(
        (moves) => moves[id]['revision'] = revision,
        current: active,
      );
      if (!active()) return;
      late final NostrEvent accepted;
      try {
        accepted = await session.publishWorkspace(
          content: _crypto.encrypt(payload, maxBytes: 128 * 1024),
          revision: revision,
          soloCoordinate: importsLegacy ? MeGroups.coordinate(community) : null,
          teamRevision: legacy.first?.id,
          soloRevision: legacy.last?.id,
          createdAt: max(currentUnixSeconds(), _workspaceCreatedAt + 1),
          active: () => active() && legacyCurrent(),
        );
      } on SignedEventUnacknowledged {
        rethrow;
      } on RelayEventRejectedException catch (error) {
        uncertainRevision = null;
        await _updatePending(
          (moves) => moves[id].remove('revision'),
          current: active,
        );
        if (error.message.endsWith('conflict: workspace dependency changed')) {
          continue;
        }
        if (error.message.endsWith('conflict: workspace revision changed')) {
          conflict = true;
          continue;
        }
        rethrow;
      } catch (error) {
        await _updatePending(
          (moves) => moves[id].remove('revision'),
          current: active,
        );
        uncertainRevision = null;
        if (error is StateError && active() && !legacyCurrent()) continue;
        rethrow;
      }
      if (!active()) return;
      _mergeWorkspace(accepted);
      _onChanged();
      return;
    }
    throw StateError('Workspaces are changing. Try the move again.');
  }
}

class WorkspaceFilingConflict extends StateError {
  WorkspaceFilingConflict()
    : super('This chat moved on another device. Choose a workspace to retry.');
}
