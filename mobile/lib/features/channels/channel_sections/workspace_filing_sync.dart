part of 'channel_sections_manager.dart';

extension WorkspaceFilingSync on ChannelSectionsManager {
  Future<void> _discoverFiling() async {
    final session = _relaySession;
    if (_disposed ||
        !_remoteEnabled ||
        session == null ||
        _workspace == null ||
        _checkingCapability ||
        supportsFiling) {
      return;
    }
    _checkingCapability = true;
    try {
      supportsFiling =
          await session.supportsWorkspaceFiling() &&
          !_disposed &&
          _servesThisCommunity;
      if (supportsFiling) {
        _onChanged();
        _resumeFilings();
      }
    } catch (_) {
      if (!_disposed) {
        _filingRetry?.cancel();
        _filingRetry = Timer(const Duration(seconds: 30), _discoverFiling);
      }
      // Without positive discovery the picker stays read-only.
    } finally {
      _checkingCapability = false;
    }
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

  void _resumeFilings() {
    if (_disposed || !_remoteEnabled) return;
    if (_workspace == null) {
      if (_pending.isNotEmpty && !_checkingLegacy) {
        unawaited(_confirmLegacyFilings());
      }
      return;
    }
    if (!supportsFiling) return;
    for (final entry in _pending.entries) {
      _startFiling(entry.key, entry.value['target'] as String?);
    }
  }

  // Creation already filed these chats in Solo. Before retiring the handoff,
  // verify that an unseen unified record has not taken ownership.
  Future<void> _confirmLegacyFilings() async {
    _checkingLegacy = true;
    final pending = _pending;
    var confirmed = false;
    try {
      final events = await _relaySession!.queryRelay([
        NostrFilter(
          kinds: const [EventKind.readState],
          authors: [pubkey],
          tags: const {
            '#d': [workspaceCoordinate],
          },
          limit: 1,
          extensions: const {'consistency': 'strong'},
        ),
      ]);
      if (_disposed || !_servesThisCommunity) return;
      if (events.isNotEmpty) {
        _mergeWorkspace(events.single);
        if (_workspace == null) {
          throw StateError('Could not verify workspaces.');
        }
        _onChanged();
      } else if (_workspace == null) {
        await _updatePending((moves) {
          for (final entry in pending.entries) {
            if (moves[entry.key]?['token'] == entry.value['token']) {
              moves.remove(entry.key);
            }
          }
        }, current: () => _workspace == null);
        confirmed = true;
      }
    } catch (_) {
      if (!_disposed && _filingRetry?.isActive != true) {
        _filingRetry = Timer(const Duration(seconds: 30), _resumeFilings);
      }
    } finally {
      _checkingLegacy = false;
    }
    if (confirmed || supportsFiling) _resumeFilings();
  }

  void _startFiling(String id, String? target) {
    final token = _pending[id]?['token'] as String?;
    if (token == null || !_backgroundFilings.add(token)) return;
    unawaited(
      _submitPending(id, target)
          .catchError((Object error) {
            debugPrint('[Workspace] pending filing: $error');
            // A deleted destination needs a new choice in Chat settings.
            if (_disposed ||
                error is WorkspaceUnavailable ||
                error is WorkspaceFilingConflict ||
                _filingRetry?.isActive == true) {
              return;
            }
            _filingRetry = Timer(const Duration(seconds: 30), _resumeFilings);
          })
          .whenComplete(() => _backgroundFilings.remove(token)),
    );
  }

  Future<void> enqueueFiling(String id, String target) async {
    await _rememberFiling(id, target);
    _resumeFilings();
  }

  Future<void> _rememberFiling(String id, String? target) {
    if (_disposed || !_servesThisCommunity) {
      throw StateError('Your community changed.');
    }
    return _updatePending(
      (moves) => moves[id] = {'target': target, 'token': _uuid.v4()},
    );
  }

  Future<void> fileSoloChat(String id, String? target) async {
    if (!supportsFiling) {
      throw StateError('Workspace changes are unavailable on this relay.');
    }
    await _rememberFiling(id, target);
    await _submitPending(id, target);
  }

  Future<void> _submitPending(String id, String? target) {
    final token = _pending[id]?['token'];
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
      await _saveFiling(id, target, active);
      await _updatePending((moves) => moves.remove(id), current: active);
    });
    _filing = next.catchError((Object _) {});
    return next;
  }

  Future<void> _saveFiling(
    String id,
    String? target,
    bool Function() active,
  ) async {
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
    final uncertainRevision = intent['revision'] as String?;
    var recovering = uncertainRevision != null;
    var conflict = recovering;
    var previous = intent['previous'] as String?;
    var hasPrevious = conflict;
    for (var attempt = 0; attempt < 3; attempt++) {
      if (conflict) {
        conflict = false;
        final latest = await head(workspaceCoordinate);
        if (latest == null) {
          throw StateError('Workspace layout is unavailable.');
        }
        _mergeWorkspace(latest);
      }

      final legacy = await Future.wait([
        head('channel-sections'),
        head(MeGroups.coordinate(community)),
      ]);
      bool legacyCurrent() {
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
      if (hasPrevious && placement == target) return;
      if ((recovering && uncertainRevision != revision) ||
          (hasPrevious && placement != previous)) {
        throw WorkspaceFilingConflict();
      }
      recovering = false;
      previous = placement;
      hasPrevious = true;
      final payload = workspaceFilingPayload(
        _workspacePlaintext!,
        id,
        target,
        team,
        solo,
      );
      // After an uncertain ACK a restart must inspect the retained head before
      // rebasing. A newer explicit choice for this chat takes precedence.
      await _updatePending((moves) {
        moves[id]['previous'] = previous;
        moves[id]['revision'] = revision;
      }, current: active);
      if (!active()) return;
      try {
        final accepted = await session.publishWorkspace(
          content: _crypto.encrypt(payload, maxBytes: 128 * 1024),
          revision: revision,
          soloCoordinate: MeGroups.coordinate(community),
          teamRevision: legacy.first?.id,
          soloRevision: legacy.last?.id,
          createdAt: max(currentUnixSeconds(), _workspaceCreatedAt + 1),
          active: () => active() && legacyCurrent(),
        );
        if (!active()) return;
        _mergeWorkspace(accepted);
        _onChanged();
        return;
      } on RelayEventRejectedException catch (error) {
        if (error.message.endsWith('conflict: workspace dependency changed')) {
          continue;
        }
        if (error.message.endsWith('conflict: workspace revision changed')) {
          conflict = true;
          continue;
        }
        rethrow;
      } on StateError {
        if (active() && !legacyCurrent()) continue;
        rethrow;
      }
    }
    throw StateError('Workspaces are changing. Try the move again.');
  }
}

class WorkspaceFilingConflict extends StateError {
  WorkspaceFilingConflict()
    : super('This chat moved on another device. Choose a workspace to retry.');
}
