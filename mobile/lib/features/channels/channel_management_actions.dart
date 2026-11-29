part of 'channel_management_provider.dart';

/// Builds the relay tags for setting the archived state of [channelId].
List<List<String>> buildSetChannelArchivedTags(
  String channelId, {
  required bool archived,
}) => [
  ['h', channelId],
  ['archived', archived.toString()],
];

/// Builds the relay tags for deleting [channelId].
List<List<String>> buildDeleteChannelTags(String channelId) => [
  ['h', channelId],
];

/// Why the relay refuses a history tag from an agent signer.
const _onlyPeopleShareHistory =
    "forbidden: only people can share a DM's history";

/// Why the relay refuses [DmHistory.agents] when anyone named is a person.
const _onlyAgentsJoin = 'invalid: only agents join this DM in place';

/// Re-read schedule while confirming a join, matching desktop's.
const _joinConfirmationDelays = [
  Duration.zero,
  Duration(milliseconds: 250),
  Duration(milliseconds: 750),
  Duration(milliseconds: 1500),
];

/// A join the relay accepted but this client could not yet confirm or show.
///
/// The membership may already exist. [ChannelActions.recheckJoin] checks
/// again without a second write.
class ChannelJoinUnconfirmed implements Exception {
  const ChannelJoinUnconfirmed();

  @override
  String toString() => 'Join was sent but is not confirmed yet';
}

/// An add to a DM the relay accepted into another DM, [channelId], that
/// this client could not yet confirm or show. [ChannelActions.openAddedDm]
/// checks again without sending the add again.
class DmAddUnconfirmed implements Exception {
  const DmAddUnconfirmed(this.channelId);

  final String channelId;

  @override
  String toString() => 'Added. Tap Add again to open the DM.';
}

/// How long a DM agent refusal waits for profiles before naming with what
/// it has.
const _refusalNamingDeadline = Duration(milliseconds: 1500);

class ChannelActions {
  final Ref _ref;
  final RelaySessionNotifier _session;
  final SignedEventRelay _signedEventRelay;
  final String? _currentPubkey;
  final bool Function()? _isCommunityValid;

  ChannelActions({
    required Ref ref,
    required RelaySessionNotifier session,
    required SignedEventRelay signedEventRelay,
    required String? currentPubkey,
    bool Function()? isCommunityValid,
  }) : _ref = ref,
       _session = session,
       _signedEventRelay = signedEventRelay,
       _currentPubkey = currentPubkey,
       _isCommunityValid = isCommunityValid;

  Future<Channel> createChannel({
    String? channelId,
    required String name,
    required String channelType,
    required String visibility,
    List<String> labels = const [],
    String? description,
    int? ttlSeconds,
    bool waitForChannelList = true,
  }) async {
    final resolvedChannelId = channelId ?? _newUuidV4();
    final tags = buildCreateChannelTags(
      channelId: resolvedChannelId,
      name: name,
      channelType: channelType,
      visibility: visibility,
      labels: labels,
      description: description,
      ttlSeconds: ttlSeconds,
    );
    _ensureCommunityValid();
    await _signedEventRelay.submit(kind: 9007, content: '', tags: tags);
    _ensureCommunityValid();
    if (!waitForChannelList) {
      // Solo can open from its own confirmed metadata and roster. Reconcile
      // the sidebar independently of unrelated channels' message history.
      _ref.invalidate(channelsProvider);
      return await findJoinedChannel(resolvedChannelId) ??
          (throw StateError('Channel was created but is not visible yet'));
    }
    return _refreshChannelsAndRead(resolvedChannelId);
  }

  /// Read one channel for creation recovery without reloading every membership
  /// and every channel's recent messages. Missing membership fails closed.
  Future<Channel?> findJoinedChannel(String channelId) async {
    _ensureCommunityValid();
    // One query per kind: stale kind:39000 revisions from before the relay's
    // d_tag backfill can linger and would crowd the roster out of a shared
    // limit.
    Future<NostrEvent?> latest(int kind) async {
      final events = await _session.fetchHistory(
        NostrFilter(
          kinds: [kind],
          tags: {
            '#d': [channelId],
          },
          limit: 1,
        ),
      );
      return events
          .where((e) => e.kind == kind && e.getTagValue('d') == channelId)
          .firstOrNull;
    }

    final metadataRequest = latest(39000);
    final rosterRequest = latest(39002);
    // Future.wait rethrows the first failure unchanged.
    await Future.wait(eagerError: true, [metadataRequest, rosterRequest]);
    final metadata = await metadataRequest;
    final roster = await rosterRequest;
    _ensureCommunityValid();
    if (metadata == null || roster == null) return null;
    final members = membersFromEvent(roster);
    if (!members.any((m) => m.pubkey == _currentPubkey)) return null;
    final details = channelDetailsFromEvent(metadata);
    return Channel(
      id: channelId,
      name: details.name,
      participantPubkeys: ChannelData.fromEvent(metadata).participantPubkeys,
      channelType: details.channelType,
      labels: details.labels,
      visibility: details.visibility,
      description: details.description,
      topic: details.topic,
      createdBy: details.createdBy,
      createdAt: details.createdAt,
      memberCount: members.length,
      isMember: true,
      archivedAt: details.archivedAt,
      ttlSeconds: details.ttlSeconds,
      ttlDeadline: details.ttlDeadline,
    );
  }

  /// Open (or create) a DM channel with the given pubkeys.
  ///
  /// This submits a kind:41010 command event; the relay responds with an OK
  /// message whose content carries `response:{...}` containing the new
  /// `channel_id`. With [waitForChannelList] false, the DM opens from its own
  /// metadata and roster while the channel list reconciles in the background,
  /// since a full reload can take many seconds on a large account or slow
  /// connection. Callers that depend on fresh list state, such as hidden-DM
  /// resurfacing, keep the default.
  ///
  /// With [includeHistory], as New Message opens, the relay picks the DM
  /// these people already share, and named agents it lacks join it with its
  /// history; the returned channel is that DM. A relay from before history
  /// ignores the tag and opens the DM of exactly these members. The relay
  /// lets only people share a DM's history, so when it refuses the tag to a
  /// signed-in agent, the open is resent without it and opens that DM too.
  Future<Channel> openDm({
    required List<String> pubkeys,
    bool waitForChannelList = true,
    bool includeHistory = false,
  }) async {
    _ensureCommunityValid();
    Future<NostrEvent> submit({required bool includeHistory}) =>
        _signedEventRelay.submit(
          kind: 41010,
          content: '',
          tags: [
            for (final pk in pubkeys) ['p', pk],
            if (includeHistory) ['history', 'include'],
          ],
        );
    NostrEvent result;
    try {
      try {
        result = await submit(includeHistory: includeHistory);
      } catch (error) {
        if (!includeHistory ||
            relayErrorText(error) != _onlyPeopleShareHistory) {
          rethrow;
        }
        _ensureCommunityValid();
        result = await submit(includeHistory: false);
      }
    } on StateError {
      rethrow;
    } catch (error) {
      await _throwIfAgentRefused(
        relayErrorText(error),
        adding: false,
        context: pubkeys,
      );
      rethrow;
    }
    _ensureCommunityValid();
    final response = parseCommandResponse(result.content);
    final channelId = response?['channel_id'] as String?;
    if (channelId == null || channelId.isEmpty) {
      throw Exception('Relay did not return a DM channel id');
    }
    if (waitForChannelList) return _refreshChannelsAndRead(channelId);
    unawaited(_ref.read(channelsProvider.notifier).refresh());
    // Reopening a hidden DM unhides it, but the relay still accepts the open
    // when that visibility snapshot fails. Check it here so the failure shows
    // and Done can retry, rather than leaving the DM hidden from the sidebar.
    // A newly created DM cannot be in an older snapshot.
    final pk = _currentPubkey;
    final hiddenRequest = pk == null || response?['created'] == true
        ? Future.value(const <NostrEvent>[])
        : _session.fetchHistory(NostrFilters.hiddenDms(pk));
    final channelRequest = findJoinedChannel(channelId);
    await Future.wait(eagerError: true, [hiddenRequest, channelRequest]);
    _ensureCommunityValid();
    if (hiddenDmIdsFromEvents(await hiddenRequest).contains(channelId)) {
      throw StateError('DM was opened but is still hidden');
    }
    final channel =
        await channelRequest ??
        (throw StateError('DM was opened but is not visible yet'));
    _ref.read(channelsProvider.notifier).rememberOpened(channel);
    return channel;
  }

  Future<void> addMembers({
    required String channelId,
    required List<String> pubkeys,
    String role = 'member',
  }) async {
    final normalizedRole = role.trim();
    if (normalizedRole.isEmpty) {
      throw ArgumentError.value(role, 'role', 'must not be empty');
    }
    final normalizedPubkeys = {
      for (final pubkey in pubkeys)
        if (pubkey.trim().isNotEmpty) pubkey.trim().toLowerCase(),
    };
    _ensureCommunityValid();
    // Per-pubkey failures are collected rather than thrown on the spot: one
    // relay rejection must not skip the remaining adds or the invalidation
    // below, which would leave the members list stale for the adds that landed.
    final failures = <String, String>{};
    for (final pubkey in normalizedPubkeys) {
      // Outside the catch: a community switch mid-loop must abort the whole
      // add, not be recorded as this pubkey's rejection.
      _ensureCommunityValid();
      try {
        await _signedEventRelay.submit(
          kind: 9000,
          content: '',
          tags: [
            ['h', channelId],
            ['p', pubkey],
            ['role', normalizedRole],
          ],
        );
      } catch (error) {
        failures[pubkey] = relayErrorText(error);
      }
    }
    _ensureCommunityValid();
    _ref.invalidate(channelMembersProvider(channelId));
    _ref.invalidate(channelBotPubkeysProvider(channelId));
    if (failures.isNotEmpty) {
      throw AddMembersException(failures);
    }
  }

  /// Adds [pubkeys] to the DM [channelId] (kind:41011) and returns the DM
  /// they ended up in. With [DmHistory.include] they join this DM and can read
  /// it, unless the grown group already has a DM, which is returned instead.
  /// With [DmHistory.startNew], or when a person joins a DM of at most one
  /// person, they start a new DM of its people and them. [DmHistory.ask]
  /// throws [DmNeedsHistoryChoice] when a person would join a DM of two or
  /// more people. When that other DM cannot be confirmed yet, throws
  /// [DmAddUnconfirmed] with its id. The relay lets only people share a DM's
  /// history, so when it refuses the history tag to a signed-in agent, the add
  /// is resent as [DmHistory.startNew]. [DmHistory.agents] is never resent:
  /// it adds agents to this DM or changes nothing.
  Future<Channel> addToDm({
    required String channelId,
    required List<String> pubkeys,
    required DmHistory history,
  }) async {
    final id = await _addToDm(
      channelId: channelId,
      pubkeys: pubkeys,
      history: history,
    );
    await _refreshChannelState(channelId);
    if (id == channelId) {
      return (await _ref.read(channelsProvider.future)).firstWhere(
        (channel) => channel.id == channelId,
        orElse: () => throw Exception('DM is not visible yet'),
      );
    }
    return openAddedDm(id);
  }

  /// Adds the agents [pubkeys] to the DM [channelId] in place, or throws and
  /// changes nothing: [DmHistory.agents]. Once this returns they are members;
  /// a send can count them with `withConfirmedDmMembers`. Only this DM's
  /// details are reloaded; the channel list catches up in the background, so
  /// the send can follow at once. [mayPublish] is asked right before the add
  /// goes out; a false answer throws [StateError] and sends nothing. A
  /// [RelayAckTimeoutError] or [RelayAckLostError] means the add went out
  /// but its outcome is unknown.
  Future<void> addAgentsToDm({
    required String channelId,
    required List<String> pubkeys,
    Future<bool> Function()? mayPublish,
  }) async {
    final id = await _addToDm(
      channelId: channelId,
      pubkeys: pubkeys,
      history: DmHistory.agents,
      mayPublish: mayPublish,
    );
    // The relay never moves this add; anything else is not this DM.
    if (id != channelId) throw Exception(dmAgentsOnlyMessage);
    _invalidateChannelDetails(channelId);
    unawaited(_ref.read(channelsProvider.notifier).refresh());
  }

  /// Submits a kind:41011 add and returns the id of the DM it landed in.
  Future<String> _addToDm({
    required String channelId,
    required List<String> pubkeys,
    required DmHistory history,
    Future<bool> Function()? mayPublish,
  }) async {
    _ensureCommunityValid();
    Future<NostrEvent> submit(DmHistory history) => _signedEventRelay.submit(
      kind: 41011,
      content: '',
      tags: [
        ['h', channelId],
        for (final pubkey in pubkeys) ['p', pubkey],
        if (history != DmHistory.startNew)
          [
            'history',
            switch (history) {
              DmHistory.ask => 'ask',
              DmHistory.agents => 'agents',
              _ => 'include',
            },
          ],
      ],
      mayPublish: mayPublish,
    );
    NostrEvent result;
    try {
      try {
        result = await submit(history);
      } catch (error) {
        if (history == DmHistory.startNew ||
            history == DmHistory.agents ||
            relayErrorText(error) != _onlyPeopleShareHistory) {
          rethrow;
        }
        _ensureCommunityValid();
        result = await submit(DmHistory.startNew);
      }
    } on StateError {
      rethrow;
    } catch (error) {
      // An agents add that went out unanswered is unconfirmed, not refused.
      if (history == DmHistory.agents &&
          (error is RelayAckTimeoutError || error is RelayAckLostError)) {
        rethrow;
      }
      final reason = relayErrorText(error);
      // A relay from before "ask" refuses it by name; it needs the choice too.
      if (history == DmHistory.ask &&
          (reason == 'needs-choice: history' ||
              reason == 'invalid: history must be "include", got "ask"')) {
        throw const DmNeedsHistoryChoice();
      }
      if (history == DmHistory.agents) {
        if (reason == _onlyAgentsJoin) {
          throw Exception(dmAgentsOnlyMessage);
        }
      }
      await _throwIfAgentRefused(
        reason,
        adding: true,
        // channelById also finds a DM opened ahead of the list.
        context: [
          ...?_ref
              .read(channelsProvider.notifier)
              .channelById(channelId)
              ?.participantPubkeys,
          ...pubkeys,
        ],
      );
      throw Exception(
        reason.contains('at most 9 people')
            ? dmAdditionFailedMessage
            : 'Couldn’t add them. Try again.',
      );
    }
    _ensureCommunityValid();
    final id = parseCommandResponse(result.content)?['channel_id'] as String?;
    if (id == null || id.isEmpty) {
      throw Exception('Relay did not return a DM channel id');
    }
    return id;
  }

  /// Throws [DmAgentRefused] naming the agent when [reason] is an agent's
  /// add-policy refusal of a DM. The agent and its verified owner are named
  /// as the app's identity labels do, compared against [context] (the DM's
  /// people, as its own label compares them) and this account, so namesakes
  /// stay distinguishable, using whichever of them are cached. A failed name
  /// read still refuses, without the name.
  Future<void> _throwIfAgentRefused(
    String reason, {
    required bool adding,
    required Iterable<String> context,
  }) async {
    final refusal = dmAgentPolicyRefusal(reason);
    if (refusal == null) return;
    final cache = _ref.read(userCacheProvider.notifier);
    // The relay has already refused: profiles get one short deadline, then
    // the message uses the best names loaded so far.
    final deadline = Future<void>.delayed(_refusalNamingDeadline);
    Future<void> load(Iterable<String> keys) => keys.isEmpty
        ? Future.value()
        : Future.any([
            cache.resolve(keys.toList()).then<void>((_) {}),
            deadline,
          ]).catchError((Object _) {});
    final keys = {
      refusal.agent,
      for (final key in [...context, ?_currentPubkey])
        if (isHexPubkey(key.toLowerCase())) key.toLowerCase(),
    };
    // Wait only for names the sentence uses: the agent's, and its owner's
    // when the refusal names who may add it. Other keys label from cache,
    // except that a namesake in the context needs both agents' owners, read
    // together, to tell the two apart.
    await load([refusal.agent]);
    var sources = _ref.read(identityNameSourcesProvider);
    final owner = sources.factFor(refusal.agent)?.ownerPubkey;
    String? nameOf(String? key) =>
        key == null ? null : sources.factFor(key)?.name.trim().toLowerCase();
    final clashing = {nameOf(refusal.agent), ?nameOf(owner)};
    final namesakes = [
      for (final key in keys)
        if (key != refusal.agent && clashing.contains(nameOf(key))) key,
    ];
    final owners = {
      if (refusal.ownerOnly || namesakes.isNotEmpty) ?owner,
      for (final key in namesakes) ?sources.factFor(key)?.ownerPubkey,
    };
    if (owners.isNotEmpty) {
      await load(owners);
      sources = _ref.read(identityNameSourcesProvider);
    }
    _ensureCommunityValid();
    final names = sources.scope(
      {...keys, ...owners},
      agentPubkeys: {refusal.agent},
    );
    throw DmAgentRefused(
      dmAgentRefusedMessage(
        adding: adding,
        ownerOnly: refusal.ownerOnly,
        agent: names.hasName(refusal.agent)
            ? names.labelFor(refusal.agent)
            : null,
        owner: owner != null && names.hasName(owner)
            ? names.labelFor(owner)
            : null,
      ),
    );
  }

  /// Confirms through the writer that the current user is in the DM
  /// [channelId] an add landed in, and returns it, without sending the add
  /// again. Throws [DmAddUnconfirmed] when it cannot be confirmed or shown.
  Future<Channel> openAddedDm(String channelId) async {
    try {
      await recheckJoin(channelId);
    } on ChannelJoinUnconfirmed {
      throw DmAddUnconfirmed(channelId);
    }
    final channels = await _ref.read(channelsProvider.future);
    _ensureCommunityValid();
    return channels.firstWhere(
      (channel) => channel.id == channelId,
      orElse: () => throw DmAddUnconfirmed(channelId),
    );
  }

  void _ensureCommunityValid() {
    if (_isCommunityValid?.call() == false) {
      throw ActiveCommunityChangedError(
        'Channel action cancelled because the active community changed',
      );
    }
  }

  /// Joins [channelId] and returns once the channel list shows the
  /// membership.
  ///
  /// A refused join throws the relay's error. An accepted join that cannot
  /// be confirmed or shown yet throws [ChannelJoinUnconfirmed].
  Future<void> joinChannel(String channelId) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 9021,
      content: '',
      tags: [
        ['h', channelId],
      ],
    );
    await recheckJoin(channelId);
  }

  /// Confirms an accepted join without sending it again, then shows it.
  ///
  /// The relay can acknowledge the join before its roster reflects it, and
  /// replicas can lag the writer for many seconds, so each roster read pins
  /// the writer pool with `consistency: strong`. Only the relay's HTTP query
  /// path honors that; a WebSocket REQ reads replicas.
  Future<void> recheckJoin(String channelId) async {
    final pubkey = _currentPubkey;
    if (pubkey == null) {
      throw StateError('No signing identity available');
    }
    var confirmed = false;
    for (final delay in _joinConfirmationDelays) {
      if (delay > Duration.zero) await Future<void>.delayed(delay);
      _ensureCommunityValid();
      final List<NostrEvent> rosters;
      try {
        rosters = await _session.queryRelay([
          NostrFilter(
            kinds: const [39002],
            tags: {
              '#d': [channelId],
              '#p': [pubkey],
            },
            limit: 1,
            extensions: const {'consistency': 'strong'},
          ),
        ]);
      } catch (error) {
        debugPrint('Join confirmation read failed: $error');
        throw const ChannelJoinUnconfirmed();
      }
      confirmed = rosters.any(
        (event) => event.kind == 39002 && event.getTagValue('d') == channelId,
      );
      if (confirmed) break;
    }
    if (!confirmed) throw const ChannelJoinUnconfirmed();
    _ensureCommunityValid();
    final bool shown;
    try {
      shown = await _ref
          .read(channelsProvider.notifier)
          .installConfirmedJoin(channelId);
    } catch (error) {
      _ensureCommunityValid();
      debugPrint('Showing a confirmed join failed: $error');
      throw const ChannelJoinUnconfirmed();
    }
    _ensureCommunityValid();
    _invalidateChannelDetails(channelId);
    if (!shown) throw const ChannelJoinUnconfirmed();
  }

  Future<void> leaveChannel(
    String channelId, {
    Future<bool> Function()? mayPublish,
  }) async {
    _ensureCommunityValid();
    final scope = _ref.read(savedMessageScopeProvider);
    await _signedEventRelay.submit(
      kind: 9022,
      content: '',
      tags: [
        ['h', channelId],
      ],
      mayPublish: mayPublish,
    );
    _ensureCommunityValid();
    await _finishConfirmedRemoval(channelId, scope);
  }

  /// Updates the user-editable channel metadata and refreshes cached details.
  Future<void> updateChannel({
    required String channelId,
    String? name,
    String? description,
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 9002,
      content: '',
      tags: buildUpdateChannelTags(
        channelId: channelId,
        name: name,
        description: description,
      ),
    );
    _ensureCommunityValid();
    await _refreshChannelState(channelId);
  }

  Future<void> convertSolo(
    String channelId, {
    required bool personalChat,
  }) async {
    _ensureCommunityValid();
    final channel = await findJoinedChannel(channelId);
    if (channel == null || !channel.isSolo || channel.isArchived) {
      throw StateError('This Solo is no longer available for conversion.');
    }
    // Remove legacy placement first while the relay label still identifies the
    // conversation as Solo. Retrying after a rejected metadata write is safe.
    if (personalChat) {
      final sync = _ref.read(meSyncProvider);
      final head = await sync.head();
      if (head != null && sync.decode(head).channels.contains(channelId)) {
        await sync.update(
          (groups) => MeGroups(
            groups: groups.groups,
            channels: groups.channels.where((id) => id != channelId).toList(),
            assignments: groups.assignments,
          ),
          mayFile: () => _ref.read(channelSectionsProvider).editable,
        );
      }
    }
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 9002,
      content: '',
      tags: buildSoloConversionTags(channelId, channel.labels),
    );
    _ensureCommunityValid();
    await _refreshChannelState(channelId);
  }

  /// Archives the channel and refreshes its cached state.
  Future<void> archiveChannel(String channelId) =>
      _setChannelArchived(channelId, archived: true);

  /// Unarchives the channel and refreshes its cached state.
  Future<void> unarchiveChannel(String channelId) =>
      _setChannelArchived(channelId, archived: false);

  Future<void> _setChannelArchived(
    String channelId, {
    required bool archived,
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 9002,
      content: '',
      tags: buildSetChannelArchivedTags(channelId, archived: archived),
    );
    _ensureCommunityValid();
    await _refreshChannelState(channelId);
  }

  /// Deletes the channel and refreshes its cached state.
  Future<void> deleteChannel(String channelId) async {
    _ensureCommunityValid();
    final scope = _ref.read(savedMessageScopeProvider);
    await _signedEventRelay.submit(
      kind: 9008,
      content: '',
      tags: buildDeleteChannelTags(channelId),
    );
    _ensureCommunityValid();
    await _finishConfirmedRemoval(channelId, scope);
  }

  Future<void> _finishConfirmedRemoval(
    String channelId,
    SavedMessageScope? scope,
  ) async {
    if (scope != null) {
      final recorded = _ref
          .read(savedMessageStoreProvider)
          .removeChannel(scope, channelId, deferDisk: true);
      invalidateSavedMessagePreviews(_ref, channelId);
      await recorded;
    }
    _ensureCommunityValid();
    _ref.read(channelsProvider.notifier).noteConfirmedRemoval(channelId);
    await _refreshChannelState(channelId);
  }

  Future<void> setCanvas({
    required String channelId,
    required String content,
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 40100,
      content: content,
      tags: [
        ['h', channelId],
      ],
    );
    _ensureCommunityValid();
    _ref.invalidate(channelCanvasProvider(channelId));
  }

  /// User search by profile name ([RelaySessionNotifier.searchProfiles]).
  Future<List<DirectoryUser>> searchUsers(String query, {int limit = 8}) async {
    final trimmed = query.trim();
    if (trimmed.isEmpty) return const [];

    final events = await _session.searchProfiles(trimmed, limit: limit);
    final people = await _ref
        .read(verifiedProfilesProvider.notifier)
        .searched(events);
    return directoryUsersFromSearch(people, alphabetize: false)
        .where(
          (user) =>
              _currentPubkey == null ||
              user.pubkey.toLowerCase() != _currentPubkey,
        )
        .toList();
  }

  Future<Channel> _refreshChannelsAndRead(String channelId) async {
    _ensureCommunityValid();
    await _ref.read(channelsProvider.notifier).refresh();
    _ensureCommunityValid();
    final channels = await _ref.read(channelsProvider.future);
    _ensureCommunityValid();
    return channels.firstWhere(
      (channel) => channel.id == channelId,
      orElse: () =>
          throw Exception('Channel was created but is not visible yet'),
    );
  }

  Future<void> _refreshChannelState(String channelId) async {
    _ensureCommunityValid();
    await _ref.read(channelsProvider.notifier).refresh();
    _ensureCommunityValid();
    _invalidateChannelDetails(channelId);
  }

  void _invalidateChannelDetails(String channelId) {
    _ref.invalidate(channelDetailsProvider(channelId));
    _ref.invalidate(channelMembersProvider(channelId));
    _ref.invalidate(channelBotPubkeysProvider(channelId));
    _ref.invalidate(channelCanvasProvider(channelId));
  }

  String _newUuidV4() {
    final bytes = List<int>.generate(16, (_) => _random.nextInt(256));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    final hex = bytes
        .map((byte) => byte.toRadixString(16).padLeft(2, '0'))
        .join();
    return '${hex.substring(0, 8)}-'
        '${hex.substring(8, 12)}-'
        '${hex.substring(12, 16)}-'
        '${hex.substring(16, 20)}-'
        '${hex.substring(20, 32)}';
  }

  Future<void> changeMemberRole({
    required String channelId,
    required String pubkey,
    required String role,
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 9000,
      content: '',
      tags: [
        ['h', channelId],
        ['p', pubkey.toLowerCase()],
        ['role', role],
      ],
    );
    _ensureCommunityValid();
    _ref.invalidate(channelMembersProvider(channelId));
    _ref.invalidate(channelBotPubkeysProvider(channelId));
  }

  Future<void> removeMember({
    required String channelId,
    required String pubkey,
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: 9001,
      content: '',
      tags: [
        ['h', channelId],
        ['p', pubkey.toLowerCase()],
      ],
    );
    _ensureCommunityValid();
    _ref.invalidate(channelMembersProvider(channelId));
    _ref.invalidate(channelBotPubkeysProvider(channelId));
    // A DM's title and portraits come from the list's participants, which the
    // relay republished before accepting the removal. List entries for other
    // channels don't show members, so they need no re-read.
    final channels = _ref.read(channelsProvider.notifier);
    if (channels.channelById(channelId)?.isDm ?? false) {
      unawaited(channels.refresh());
    }
  }

  /// [targetAuthor] fills the NIP-25 `p` tag, which Activity reads by `#p`.
  Future<void> addReaction(
    String eventId,
    String emoji, {
    required String targetAuthor,
  }) async {
    final shortcode = normalizeShortcode(emoji);
    final emojiUrl = reactionEmojiUrl(
      emoji,
      _ref.read(customEmojiListProvider),
    );
    await _signedEventRelay.submit(
      kind: EventKind.reaction,
      content: emoji,
      tags: [
        ['e', eventId],
        ['p', targetAuthor],
        if (shortcode != null && emojiUrl != null)
          ['emoji', shortcode, emojiUrl],
      ],
    );
  }

  Future<void> removeReaction(String reactionEventId, String emoji) async {
    await _signedEventRelay.submit(
      kind: EventKind.deletion,
      content: '',
      tags: [
        ['e', reactionEventId],
      ],
    );
  }

  Future<void> editMessage({
    required String channelId,
    required String eventId,
    required String content,
    List<List<String>> mediaTags = const [],
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: EventKind.streamMessageEdit,
      content: content,
      tags: [
        ['h', channelId],
        ['e', eventId],
        ...mediaTags,
      ],
    );
    _ensureCommunityValid();
  }

  Future<void> deleteMessage({
    required String channelId,
    required String eventId,
  }) async {
    _ensureCommunityValid();
    await _signedEventRelay.submit(
      kind: EventKind.deletion,
      content: '',
      tags: buildDeleteMessageTags(channelId: channelId, eventId: eventId),
    );
    _ensureCommunityValid();
  }

  static final Random _random = Random.secure();
}

final channelActionsProvider = Provider<ChannelActions>((ref) {
  final relayConfig = ref.watch(relayConfigProvider);
  final currentPubkey = ref.watch(currentPubkeyProvider);
  final session = ref.read(relaySessionProvider.notifier);
  return ChannelActions(
    ref: ref,
    session: session,
    signedEventRelay: SignedEventRelay(
      session: session,
      nsec: relayConfig.nsec,
    ),
    currentPubkey: currentPubkey,
    isCommunityValid: () =>
        ref.read(relayConfigProvider).isSameCommunity(relayConfig),
  );
});
