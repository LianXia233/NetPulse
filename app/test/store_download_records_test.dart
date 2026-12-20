import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:netpulse/bridge.dart';
import 'package:netpulse/store.dart';

Map<String, dynamic> _record(int i) => {
  'id': 'task-$i',
  'url': 'https://example.com/file-$i.bin',
  'name': 'file-$i.bin',
  'dir': '/tmp',
  'status': 'done',
  'size': 100,
  'done': 100,
  'created': '2026-12-20T00:00:00.000Z',
};

void main() {
  late Directory dir;

  setUp(() {
    dir = Directory.systemTemp.createTempSync('netpulse_store_test_');
    NativeInfo.filesDir = dir.path;
    NativeInfo.initialized = true;
  });

  tearDown(() {
    if (dir.existsSync()) dir.deleteSync(recursive: true);
  });

  test('下载任务记录不会按数量自动淘汰，重启后仍全部保留', () async {
    final store = AppStore();
    await store.load();
    for (var i = 0; i < 240; i++) {
      store.upsertDownloadRecord(_record(i), persist: false);
    }
    expect(store.downloadRecords.length, 240);
    await store.save();

    final reloaded = AppStore();
    await reloaded.load();
    expect(reloaded.downloadRecords.length, 240);
    expect(
      reloaded.findDownloadRecord(
        AppStore.downloadRecordKey({
          'url': 'https://example.com/file-0.bin',
          'dir': '/tmp',
          'name': 'file-0.bin',
        }),
      ),
      isNotNull,
    );
  });

  test('主状态文件损坏时从备份恢复下载记录', () async {
    final store = AppStore();
    await store.load();
    store.upsertDownloadRecord(_record(1), persist: false);
    await store.save();
    store.upsertDownloadRecord(_record(2), persist: false);
    await store.save();

    // 模拟写入中断导致主文件损坏；上一次完整快照在主文件对应的 .bak 中。
    await File('${NativeInfo.filesDir}/netpulse_state.json')
        .writeAsString('{broken');

    final reloaded = AppStore();
    await reloaded.load();
    expect(reloaded.downloadRecords, isNotEmpty);
    expect(reloaded.downloadRecords.any((r) => r['name'] == 'file-1.bin'), isTrue);
  });
}
