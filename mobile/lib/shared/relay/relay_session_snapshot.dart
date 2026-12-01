part of 'relay_session.dart';

extension on RelaySessionNotifier {
  /// Reads only the changes since [after] when that cursor belongs to this
  /// relay origin, identity and community and the relay offers deltas;
  /// otherwise reads a complete snapshot. Throws if discovery, completeness,
  /// scope or event validation fails.
  Future<ReadStateRead> _fetchReadStateSnapshot(
    Duration timeout,
    ReadStateCursor? after,
    void Function()? onCompleteQuery,
  ) async {
    if (_disposed || _ageRestricted) {
      throw StateError('Relay session is unavailable');
    }
    final generation = _contextGeneration;
    final config = _snapshotConfig;
    final nsec = config.nsec;
    if (nsec == null || nsec.isEmpty) {
      throw StateError('Snapshot requires a signing identity');
    }
    final viewer = nostr.Keys(nsec).public;
    void checkContext() {
      if (_disposed ||
          _ageRestricted ||
          generation != _contextGeneration ||
          _snapshotConfig.baseUrl != config.baseUrl ||
          _snapshotConfig.nsec != nsec) {
        throw StateError('Snapshot belongs to a retired session');
      }
    }

    // Only the `/query` POST is a [RelayCall.query]; the discovery GET is not.
    Future<http.Response> send(
      http.Request Function() buildRequest,
      int maxBytes, {
      bool query = false,
    }) async {
      // Honor a relay pause, as every socket send does: a backoff retry or
      // resume inside it would spend the quota user actions need. The
      // request is built after the wait so its NIP-98 signature is fresh.
      if (_rateLimitGate.isActive) {
        await _rateLimitGate.wait();
        checkContext();
      }
      final response = await _httpQueryClient.sendBounded(
        buildRequest(),
        maxBytes: maxBytes,
        timeout: timeout,
        call: query ? RelayCall.query : null,
        decorate: (client, active) => HostedRelayHttpClient(
          _snapshotAuth,
          config,
          inner: client,
          canSend: () =>
              active() && !_disposed && generation == _contextGeneration,
        ),
      );
      checkContext();
      if (response.statusCode < 200 || response.statusCode >= 300) {
        final text = relayResponseText(
          response.bodyBytes,
          response.headers['content-type'],
          maxInflatedBytes: maxBytes,
        );
        _activateRateLimitGateFromHttpError(text);
        throw query
            ? RelayQueryException(response.statusCode, text)
            : RelayException(response.statusCode, text);
      }
      return response;
    }

    final origin = Uri.parse(config.baseUrl);
    // The relay's CDN gzips both responses. The inflated size is capped too:
    // where the query transport leaves gzip bodies compressed (see
    // RelayHttpQueryClient), the transport cap only sees the compressed
    // bytes.
    final discovered = await send(
      () =>
          http.Request('GET', origin.resolve('/'))
            ..headers['Accept'] = 'application/nostr+json',
      64 * 1024,
    );
    final info = jsonDecode(
      relayResponseText(
        discovered.bodyBytes,
        discovered.headers['content-type'],
        maxInflatedBytes: 64 * 1024,
      ),
    );
    final descriptor = info is Map<String, dynamic>
        ? info['read_state_snapshot']
        : null;
    final community = readStateSnapshotCommunity(descriptor);
    // A cursor from another origin, identity or community says nothing about
    // this one, so that read is complete.
    var delta =
        after != null &&
        after.origin == config.baseUrl &&
        after.viewer == viewer &&
        after.community == community &&
        readStateSnapshotOffersDelta(descriptor);
    final url = origin.resolve('/query');
    Future<http.Response> query({required bool delta}) {
      final body = utf8.encode(
        jsonEncode([
          {
            'kinds': [30078],
            'authors': [viewer],
            'read_state_snapshot': 1,
            if (delta) 'received_after': after!.value,
          },
        ]),
      );
      checkContext();
      // Reported before sending, so a failed complete read is known to be
      // one even when this transport, not the caller, chose it.
      if (!delta) onCompleteQuery?.call();
      return send(
        () => http.Request('POST', url)
          ..bodyBytes = body
          ..headers.addAll({
            'Content-Type': 'application/json',
            'Authorization': buildNip98AuthHeader(
              method: 'POST',
              url: url.toString(),
              bodyBytes: body,
              nsec: nsec,
            ),
          }),
        readStateSnapshotMaxEnvelopeBytes,
        query: true,
      );
    }

    http.Response response;
    try {
      response = await query(delta: delta);
    } on RelayQueryException catch (error) {
      // During a rolling deploy or rollback, discovery can reach a relay
      // that offers deltas while this POST reaches one that predates them,
      // which refuses the cursor with 400. Read the whole snapshot instead,
      // once, with a newly signed request.
      if (!delta || error.statusCode != 400) rethrow;
      delta = false;
      response = await query(delta: false);
    }
    // Inflating, parsing and Schnorr verification must not block Flutter's
    // UI isolate.
    final ReadStateSnapshotEnvelope envelope;
    try {
      envelope = await _snapshotDecoder((
        bytes: response.bodyBytes,
        contentType: response.headers['content-type'],
        viewer: viewer,
        community: community,
        delta: delta,
      ));
    } catch (error, stackTrace) {
      // A retired session reports that, not whatever its bytes decoded to.
      checkContext();
      _diagnostics.reportError(
        error,
        stackTrace,
        operation: DiagnosticOperation.relayQuery,
      );
      rethrow;
    }
    checkContext();
    final cursor = envelope.cursor;
    return (
      events: envelope.events,
      cursor: cursor == null
          ? null
          : (
              origin: config.baseUrl,
              viewer: viewer,
              community: community,
              value: cursor,
            ),
      delta: delta,
    );
  }

  void _activateRateLimitGateFromHttpError(String body) {
    final dynamic decoded;
    try {
      decoded = jsonDecode(body);
    } on FormatException {
      return;
    }
    if (decoded is! Map<String, dynamic>) return;
    final message = decoded['error'];
    if (message is! String ||
        classifyRelayClosed(message) != RelayClosedClass.rateLimited) {
      return;
    }
    _rateLimitGate.activate(parseRateLimitRetrySeconds(message));
  }
}
