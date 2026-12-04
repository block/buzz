import 'dart:convert';
import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:path_provider/path_provider.dart';

import '../storage/serial_queue.dart';

/// The most a plugin page may keep in its cache.
const pluginCacheMaxBytes = 4 * 1024 * 1024;

/// One string a plugin page keeps across launches, so it can show its last
/// state at once and while offline. Each plugin has its own per community and
/// viewer, so one community's data never shows in another.
class PluginCache {
  PluginCache(this.file);

  /// The cache of [plugin] for [viewer] in [community], under the app's
  /// support directory.
  static Future<PluginCache> open({
    required String plugin,
    required String community,
    required String viewer,
  }) async {
    final support = await getApplicationSupportDirectory();
    final key = sha256.convert(utf8.encode('$community\n$viewer')).toString();
    return PluginCache(File('${support.path}/plugin_cache/$plugin/$key'));
  }

  final File file;
  final _writes = SerialQueue();

  /// The cached string, or null when there is none.
  Future<String?> read() async {
    try {
      return await file.readAsString();
    } on PathNotFoundException {
      return null;
    }
  }

  /// Replaces the cache with [value]. Written to a temporary file and renamed,
  /// so a crash midway leaves the previous value.
  Future<void> write(String value) => _writes.run(() async {
    final bytes = utf8.encode(value);
    if (bytes.length > pluginCacheMaxBytes) {
      throw ArgumentError(
        'Plugin cache is limited to $pluginCacheMaxBytes bytes.',
      );
    }
    await file.parent.create(recursive: true);
    final temp = File('${file.path}.tmp');
    await temp.writeAsBytes(bytes, flush: true);
    await temp.rename(file.path);
  });
}
