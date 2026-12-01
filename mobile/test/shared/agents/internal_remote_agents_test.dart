import 'dart:convert';

import 'package:buzz/shared/agents/remote_agents.dart';
import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/community/community_provider.dart';
import 'package:buzz/shared/hosted/hosted_relay_auth.dart';
import 'package:buzz/shared/hosted/organization_environment.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../../helpers/remote_agents_fixture.dart';

Community _community(String relayUrl) => Community.create(
  name: 'Organization',
  relayUrl: relayUrl,
  pubkey: fakeOwner.public,
  nsec: fakeOwner.nsec,
);

/// Runs as an internal build, for example:
/// `--dart-define=BUZZ_DISTRIBUTION=internal`
/// `--dart-define=BUZZ_BUILDERLAB_URL=https://id.example.org`
/// `--dart-define=BUZZ_BUILDERLAB_RELAYS=buzz.example.org`
void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final skip = !OrganizationEnvironment.enabled;
  final host = OrganizationEnvironment.relayHosts.firstOrNull;

  setUp(() {
    SharedPreferences.setMockInitialValues({});
    // The organization sign-in saved its community, and so its key, on this
    // device; it never fills an account identity slot.
    FlutterSecureStorage.setMockInitialValues({
      'buzz_communities': jsonEncode([
        {
          'name': 'Organization',
          'relayUrl': 'wss://$host',
          'pubkey': fakeOwner.public,
          'nsec': fakeOwner.nsec,
        },
      ]),
    });
  });

  test(
    'an internal build offers remote agents only in its organization community',
    () {
      expect(supportsRemoteAgents(_community('wss://$host')), isTrue);
      expect(supportsRemoteAgents(_community('wss://team.$host')), isFalse);
      expect(
        supportsRemoteAgents(_community('wss://test.communities.buzz.xyz')),
        isFalse,
      );
    },
    skip: skip,
  );

  test(
    'the organization sign-in lists its agents, without a public account',
    () async {
      final organization = FakeRegistry(
        bound: fakeOwner.public,
        accountOrigin: OrganizationEnvironment.origin,
      );
      organization.listed = [
        {
          'agent_pubkey': fakeAgent,
          'agent_name': 'Scout',
          'agent_id': 'agent',
          'status': 2,
        },
      ];
      // A public Builderlab session must never be asked.
      final public = FakeRegistry(signedIn: false);
      addTearDown(organization.dispose);
      addTearDown(public.dispose);
      final container = ProviderContainer(
        overrides: [
          organizationAccountProvider.overrideWithValue(organization),
          builderlabAccountProvider.overrideWithValue(public),
          activeCommunityProvider.overrideWith(
            (ref) async => _community('wss://$host'),
          ),
        ],
      );
      addTearDown(container.dispose);
      await container.read(activeCommunityProvider.future);

      expect(container.read(remoteAgentAccountProvider), same(organization));
      expect(container.read(remoteAgentsEnabledProvider), isTrue);
      final controller = container.read(remoteAgentControllerProvider);
      expect(await controller.run(controller.refresh), isTrue);
      expect(controller.failure, isEmpty);
      expect(controller.owner, fakeOwner.public);
      expect(controller.activeAgents, {fakeAgent});
      expect(organization.calls, contains('list-agents'));
      expect(public.calls, isEmpty);
      // Saved state is the organization's own, apart from any public account.
      final prefs = await SharedPreferences.getInstance();
      expect(
        prefs.getStringList(
          'remote-agent-availability:'
          '${OrganizationEnvironment.origin!.host}:${fakeOwner.public}',
        ),
        [fakeAgent],
      );

      organization.signedIn = false;
      expect(container.read(remoteAgentsEnabledProvider), isFalse);
    },
    skip: skip,
  );
}
