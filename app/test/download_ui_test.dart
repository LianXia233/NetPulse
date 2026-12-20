import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:netpulse/bridge.dart';
import 'package:netpulse/download_task_ops.dart';
import 'package:netpulse/pages/download_detail_page.dart';
import 'package:netpulse/pages/downloads_page.dart';
import 'package:netpulse/store.dart';
import 'package:netpulse/theme.dart';

void main() {
  testWidgets('已完成详情页窄屏不溢出且提供打开文件入口', (tester) async {
    tester.view.physicalSize = const Size(960, 9000);
    tester.view.devicePixelRatio = 3.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    final dir = Directory.systemTemp.createTempSync('netpulse_ui_test_');
    addTearDown(() => dir.deleteSync(recursive: true));
    NativeInfo.filesDir = dir.path;
    NativeInfo.initialized = true;
    final store = AppStore();

    final snapshot = <String, dynamic>{
      'id': 'local:done',
      'url': 'https://gh.acg2.mom/https://github.com/LianXia233/NetPulse/releases/download/v1.5.7/NetPulse-1.5.7.apk',
      'name': 'NetPulse-1.5.7.apk',
      'dir': dir.path,
      'size': 28724768,
      'done': 28724768,
      'status': 'done',
      'kind': 'http',
      'connections': 11,
      'chunk_size': 1048576,
      'chunks': const [],
      'workers': const [],
      'cdn': const [],
      'dns_servers': const [],
    };

    await tester.pumpWidget(
      AppScope(
        store: store,
        child: MaterialApp(
          theme: buildPmTheme(
            brightness: Brightness.light,
            seed: store.seed,
            pureBlack: store.pureBlack,
          ),
          home: DownloadDetailPage(
            id: 'local:done',
            name: 'NetPulse-1.5.7.apk',
            dir: dir.path,
            snapshot: snapshot,
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    expect(find.text('打开文件'), findsOneWidget);
  });


  testWidgets('下载任务操作按钮横向紧凑排布且完成后提供打开', (tester) async {
    tester.view.physicalSize = const Size(1170, 2532);
    tester.view.devicePixelRatio = 3.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    final store = AppStore();
    const item = {
      'id': 'local:done',
      'url': 'https://example.com/NetPulse-1.5.7.apk',
      'name': 'NetPulse-1.5.7.apk',
      'dir': '/tmp',
      'status': 'done',
      'size': 28724768,
      'done': 28724768,
      'block_kb': 1024,
    };

    await tester.pumpWidget(
      AppScope(
        store: store,
        child: MaterialApp(
          theme: buildPmTheme(
            brightness: Brightness.light,
            seed: store.seed,
            pureBlack: store.pureBlack,
          ),
          home: Scaffold(
            body: Padding(
              padding: const EdgeInsets.all(16),
              child: DownloadTaskTile(
                item: item,
                onOpen: () {},
                onOpenFile: () async {},
                onControl: (_) async {},
                onDelete: () async {},
                accent: store.seed,
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    expect(find.text('打开'), findsOneWidget);
    final openRect = tester.getRect(find.text('打开'));
    final deleteRect = tester.getRect(find.text('删除'));
    expect((openRect.center.dy - deleteRect.center.dy).abs(), lessThan(8));
    final openPill = tester.widget<Container>(
      find.ancestor(of: find.text('打开'), matching: find.byType(Container)).first,
    );
    expect(openPill.constraints, isNull);
  });

  testWidgets('下载中任务的暂停/停止/删除按钮横向紧凑同排', (tester) async {
    tester.view.physicalSize = const Size(1170, 2532);
    tester.view.devicePixelRatio = 3.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    final store = AppStore();
    const item = {
      'id': 't1',
      'url': 'https://example.com/NetPulse-1.5.7.apk',
      'name': 'NetPulse-1.5.7.apk',
      'dir': '/tmp',
      'status': 'running',
      'size': 28724768,
      'done': 5800000,
      'mbps': 8.04,
      'block_kb': 1024,
    };
    await tester.pumpWidget(
      AppScope(
        store: store,
        child: MaterialApp(
          theme: buildPmTheme(
            brightness: Brightness.light,
            seed: store.seed,
            pureBlack: store.pureBlack,
          ),
          home: Scaffold(
            body: Padding(
              padding: const EdgeInsets.all(16),
              child: DownloadTaskTile(
                item: item,
                onOpen: () {},
                onOpenFile: () async {},
                onControl: (_) async {},
                onDelete: () async {},
                accent: store.seed,
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    final pause = tester.getRect(find.text('暂停'));
    final stop = tester.getRect(find.text('停止'));
    final delete = tester.getRect(find.text('删除'));
    expect((pause.center.dy - stop.center.dy).abs(), lessThan(8));
    expect((pause.center.dy - delete.center.dy).abs(), lessThan(8));
    expect(pause.right, lessThanOrEqualTo(stop.left));
    expect(stop.right, lessThanOrEqualTo(delete.left));
  });

  test('打开已完成文件优先使用实际存在的成品路径', () async {
    TestWidgetsFlutterBinding.ensureInitialized();
    final dir = Directory.systemTemp.createTempSync('netpulse_open_test_');
    addTearDown(() => dir.deleteSync(recursive: true));
    final file = File('${dir.path}/done.bin')..writeAsStringSync('ok');
    final calls = <MethodCall>[];
    const channel = MethodChannel('netpulse/native');
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(channel, (call) async {
      calls.add(call);
      return true;
    });
    addTearDown(() {
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(channel, null);
    });

    final err = await openDownloadedFile(
      const {'name': 'done.bin', 'dir': ''},
      dir.path,
    );
    expect(err, isNull);
    expect(calls, hasLength(1));
    expect(calls.single.method, 'openFile');
    expect((calls.single.arguments as Map)['path'], file.path);

    final missing = await openDownloadedFile(
      const {'name': 'missing.bin', 'dir': ''},
      dir.path,
    );
    expect(missing, isNotNull);
  });
}
