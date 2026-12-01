import 'package:hooks_riverpod/hooks_riverpod.dart';

typedef GifEndpoints = ({Uri search, Uri share});

/// Updated by the community's existing NIP-11 profile discovery.
final gifCapabilityProvider = Provider.family<GifCapability, Uri>(
  (ref, base) => GifCapability(base),
);

class GifCapability {
  GifCapability(this.base);
  final Uri base;
  GifEndpoints? endpoints;

  void update(Object? info) {
    endpoints = null;
    if (info is! Map ||
        info['supported_extensions'] is! List ||
        !info['supported_extensions'].contains('buzz-gif')) {
      return;
    }
    final gif = info['gif'];
    bool safe(Object? path) =>
        path is String &&
        RegExp(r'^/[A-Za-z0-9_/-]+$').hasMatch(path) &&
        !path.contains('//');
    if (gif is Map &&
        gif['provider'] == 'klipy' &&
        safe(gif['search']) &&
        safe(gif['share'])) {
      endpoints = (
        search: base.resolve(gif['search']),
        share: base.resolve(gif['share']),
      );
    }
  }
}
