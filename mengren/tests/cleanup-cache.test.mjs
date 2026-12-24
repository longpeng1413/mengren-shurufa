import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { join, resolve } from 'node:path';
import test from 'node:test';

import {
  BUILD_CACHE_LIMITS_GB,
  inspectBuildCacheBudget,
} from '../../.agents/skills/verify-mengren-shurufa/scripts/verify-mengren-shurufa.mjs';

const REPO_ROOT = resolve(import.meta.dirname, '..', '..');
const CLAUDE_MD_PATH = join(REPO_ROOT, 'CLAUDE.md');
const CLEANUP_SCRIPT_PATH = 'D:\\mengren-dev\\cleanup-cache.ps1';
const AUDIT_DIR = join(REPO_ROOT, '.audit');

function writeSizedFile(filePath, bytes) {
  mkdirSync(resolve(filePath, '..'), { recursive: true });
  writeFileSync(filePath, Buffer.alloc(bytes, 0x61));
}

function createJunction(linkPath, targetPath) {
  mkdirSync(resolve(linkPath, '..'), { recursive: true });
  execFileSync('cmd.exe', ['/c', 'mklink', '/J', linkPath, targetPath], {
    windowsHide: true,
    stdio: 'pipe',
  });
}

function removeJunctionSafe(linkPath) {
  if (!existsSync(linkPath)) return;
  spawnSync('cmd.exe', ['/c', 'rmdir', linkPath], { windowsHide: true, stdio: 'pipe' });
}

function createSandbox() {
  mkdirSync(AUDIT_DIR, { recursive: true });
  const root = mkdtempSync(join(AUDIT_DIR, 'tmp-cache-test-'));
  const repoTarget = join(root, 'repo', 'target');
  const devRoot = join(root, 'dev');
  const logPath = join(root, 'cleanup-cache.log');
  mkdirSync(repoTarget, { recursive: true });
  mkdirSync(devRoot, { recursive: true });
  return { root, repoTarget, devRoot, logPath };
}

function cleanupSandbox(sandbox, junctionPaths = []) {
  for (const linkPath of junctionPaths) {
    removeJunctionSafe(linkPath);
  }
  rmSync(sandbox.root, { recursive: true, force: true });
}

function runCleanupScript(args) {
  const res = spawnSync(
    'powershell.exe',
    ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', CLEANUP_SCRIPT_PATH, ...args],
    { encoding: 'utf8', timeout: 60_000, windowsHide: true },
  );
  assert.equal(
    res.status,
    0,
    `cleanup-cache.ps1 failed (exit ${res.status}):\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`,
  );
  return `${res.stdout || ''}\n${res.stderr || ''}`;
}

test('hard limits stay identical across CLAUDE.md, cleanup-cache.ps1 (UTF-8 BOM), and verify-mengren-shurufa.mjs', () => {
  const expected = {
    debug: 12,
    targetTotal: 20,
    devTarget: 4,
    devRelay: 1.5,
    minFreeDriveD: 25,
  };

  assert.deepEqual(BUILD_CACHE_LIMITS_GB, expected);

  const psRaw = readFileSync(CLEANUP_SCRIPT_PATH);
  assert.equal(psRaw[0], 0xef, 'cleanup-cache.ps1 must have UTF-8 BOM');
  assert.equal(psRaw[1], 0xbb, 'cleanup-cache.ps1 must have UTF-8 BOM');
  assert.equal(psRaw[2], 0xbf, 'cleanup-cache.ps1 must have UTF-8 BOM');
  const psText = psRaw.subarray(3).toString('utf8');

  const extractPsNum = (name) => {
    const m = psText.match(new RegExp(`\\$${name}\\s*=\\s*([0-9]+(?:\\.[0-9]+)?)`));
    assert.ok(m, `Missing $${name} default in cleanup-cache.ps1`);
    return Number(m[1]);
  };

  assert.deepEqual(
    {
      debug: extractPsNum('DebugLimitGB'),
      targetTotal: extractPsNum('TargetTotalLimitGB'),
      devTarget: extractPsNum('DevTargetLimitGB'),
      devRelay: extractPsNum('DevRelayLimitGB'),
      minFreeDriveD: extractPsNum('MinFreeSpaceGB'),
    },
    expected,
  );

  const claudeText = readFileSync(CLAUDE_MD_PATH, 'utf8');
  const sectionIdx = claudeText.indexOf('## 编译缓存上限与强制清理铁律');
  assert.ok(sectionIdx >= 0, 'CLAUDE.md missing ## 编译缓存上限与强制清理铁律');
  const section = claudeText.slice(sectionIdx);

  assert.match(section, /target\\debug.*硬上限\s*12\s*GB/);
  assert.match(section, /target`\s*总计.*硬上限\s*20\s*GB/);
  assert.match(section, /D:\\mengren-dev\\target.*硬上限\s*4\s*GB/);
  assert.match(section, /D:\\mengren-dev\\target-relay.*硬上限\s*1\.5\s*GB/);
  assert.match(section, /<\s*25\s*GB/);
  assert.doesNotMatch(claudeText, /target\\debug`\s*超过\s*30\s*GB/);
  assert.doesNotMatch(claudeText, /target\s*超过\s*40\s*GB/);
});

test('SimulateGradleDaemon does not block Rust target\\debug cleanup but isolates dev\\target', () => {
  const sandbox = createSandbox();
  try {
    writeSizedFile(join(sandbox.repoTarget, 'debug', 'blob.bin'), 2 * 1024 * 1024);
    writeSizedFile(join(sandbox.devRoot, 'target', 'android.bin'), 2 * 1024 * 1024);

    const output = runCleanupScript([
      '-RepoTargetRoot', sandbox.repoTarget,
      '-DevRoot', sandbox.devRoot,
      '-LogPath', sandbox.logPath,
      '-DebugLimitGB', '0.001',
      '-TargetTotalLimitGB', '10',
      '-DevTargetLimitGB', '0.001',
      '-DevRelayLimitGB', '10',
      '-MinFreeSpaceGB', '25',
      '-SimulatedFreeSpaceGB', '100',
      '-SkipProcessCheck',
      '-SimulateGradleDaemon',
    ]);

    assert.equal(existsSync(join(sandbox.repoTarget, 'debug')), false, 'target\\debug must be cleaned despite GradleDaemon');
    assert.equal(existsSync(join(sandbox.devRoot, 'target', 'android.bin')), true, 'dev\\target must be skipped when GradleDaemon is busy');
    assert.match(output, /GradleDaemon/);
  } finally {
    cleanupSandbox(sandbox);
  }
});

test('target total overflow cleans intermediate caches while preserving all protected artifacts and junctions', () => {
  const sandbox = createSandbox();
  const junctionTarget = join(sandbox.root, 'external-repo');
  const shurufaJunction = join(sandbox.devRoot, 'shurufa');
  try {
    writeSizedFile(join(junctionTarget, 'keep-repo.txt'), 1024);
    createJunction(shurufaJunction, junctionTarget);

    writeSizedFile(join(sandbox.repoTarget, 'i686-pc-windows-msvc', 'a.bin'), 1024 * 1024);
    writeSizedFile(join(sandbox.repoTarget, 'aarch64-linux-android', 'b.bin'), 1024 * 1024);
    writeSizedFile(join(sandbox.repoTarget, 'release', 'deps', 'c.bin'), 1024 * 1024);
    writeSizedFile(join(sandbox.repoTarget, 'release', 'incremental', 'd.bin'), 512 * 1024);

    const protectedFiles = [
      join(sandbox.repoTarget, 'release', 'qingjian-release-sign.exe'),
      join(sandbox.repoTarget, 'installer', 'setup.exe'),
      join(sandbox.repoTarget, 'release-dist', 'v1', 'manifest.json'),
      join(sandbox.repoTarget, 'privacy-audit', 'report.json'),
      join(sandbox.repoTarget, 'public-release', 'snapshot.txt'),
      join(sandbox.devRoot, 'sdk', 'platform-tools', 'adb.exe'),
    ];
    for (const filePath of protectedFiles) {
      writeSizedFile(filePath, 16 * 1024);
    }

    runCleanupScript([
      '-RepoTargetRoot', sandbox.repoTarget,
      '-DevRoot', sandbox.devRoot,
      '-LogPath', sandbox.logPath,
      '-DebugLimitGB', '10',
      '-TargetTotalLimitGB', '0.0005',
      '-DevTargetLimitGB', '10',
      '-DevRelayLimitGB', '10',
      '-MinFreeSpaceGB', '25',
      '-SimulatedFreeSpaceGB', '100',
      '-SkipProcessCheck',
    ]);

    assert.equal(existsSync(join(sandbox.repoTarget, 'i686-pc-windows-msvc')), false);
    assert.equal(existsSync(join(sandbox.repoTarget, 'aarch64-linux-android')), false);
    assert.equal(existsSync(join(sandbox.repoTarget, 'release', 'deps')), false);
    assert.equal(existsSync(join(sandbox.repoTarget, 'release', 'incremental')), false);

    for (const filePath of protectedFiles) {
      assert.equal(existsSync(filePath), true, `protected file must survive: ${filePath}`);
    }
    assert.equal(existsSync(shurufaJunction), true, 'dev\\shurufa junction must survive');
    assert.equal(existsSync(join(junctionTarget, 'keep-repo.txt')), true, 'junction target content must survive');
  } finally {
    cleanupSandbox(sandbox, [shurufaJunction]);
  }
});

test('low Drive D free space (< 25 GB) triggers emergency cleanup even when individual dirs are under limits', () => {
  const sandbox = createSandbox();
  try {
    writeSizedFile(join(sandbox.repoTarget, 'debug', 'small.bin'), 256 * 1024);
    writeSizedFile(join(sandbox.repoTarget, 'aarch64-linux-android', 'small.bin'), 256 * 1024);
    writeSizedFile(join(sandbox.repoTarget, 'release', 'deps', 'small.bin'), 256 * 1024);
    writeSizedFile(join(sandbox.devRoot, 'target', 'small.bin'), 256 * 1024);
    writeSizedFile(join(sandbox.devRoot, 'target-relay', 'small.bin'), 256 * 1024);

    const signTool = join(sandbox.repoTarget, 'release', 'qingjian-release-sign.exe');
    const sdkFile = join(sandbox.devRoot, 'sdk', 'ndk.txt');
    writeSizedFile(signTool, 4096);
    writeSizedFile(sdkFile, 4096);

    runCleanupScript([
      '-RepoTargetRoot', sandbox.repoTarget,
      '-DevRoot', sandbox.devRoot,
      '-LogPath', sandbox.logPath,
      '-DebugLimitGB', '12',
      '-TargetTotalLimitGB', '20',
      '-DevTargetLimitGB', '4',
      '-DevRelayLimitGB', '1.5',
      '-MinFreeSpaceGB', '25',
      '-SimulatedFreeSpaceGB', '10',
      '-SkipProcessCheck',
    ]);

    assert.equal(existsSync(join(sandbox.repoTarget, 'debug')), false);
    assert.equal(existsSync(join(sandbox.repoTarget, 'aarch64-linux-android')), false);
    assert.equal(existsSync(join(sandbox.repoTarget, 'release', 'deps')), false);
    assert.equal(existsSync(join(sandbox.devRoot, 'target')), false);
    assert.equal(existsSync(join(sandbox.devRoot, 'target-relay')), false);
    assert.equal(existsSync(signTool), true);
    assert.equal(existsSync(sdkFile), true);
  } finally {
    cleanupSandbox(sandbox);
  }
});

test('inspectBuildCacheBudget reports withinLimit accurately in normal, over-limit, and low-disk sandboxes', () => {
  const sandbox = createSandbox();
  const repoRoot = join(sandbox.root, 'repo');
  const junctionTarget = join(sandbox.root, 'huge-linked-dir');
  const linkedInsideTarget = join(sandbox.repoTarget, 'debug', 'linked-skip');
  try {
    writeSizedFile(join(junctionTarget, 'huge.bin'), 4 * 1024 * 1024);
    writeSizedFile(join(sandbox.repoTarget, 'debug', 'ok.bin'), 256 * 1024);
    createJunction(linkedInsideTarget, junctionTarget);

    const normal = inspectBuildCacheBudget({
      projectRoot: repoRoot,
      devRoot: sandbox.devRoot,
      limits: { debug: 0.001, targetTotal: 0.002, devTarget: 0.001, devRelay: 0.001, minFreeDriveD: 25 },
      freeDriveDGB: 60,
    });
    assert.equal(normal.withinLimit, true, `Expected withinLimit=true (junction should not be traversed): ${JSON.stringify(normal)}`);
    assert.deepEqual(normal.violations, []);
    assert.equal(normal.freeDriveDGB, 60);

    writeSizedFile(join(sandbox.repoTarget, 'debug', 'over.bin'), 2 * 1024 * 1024);
    writeSizedFile(join(sandbox.devRoot, 'target', 'over.bin'), 2 * 1024 * 1024);
    writeSizedFile(join(sandbox.devRoot, 'target-relay', 'over.bin'), 2 * 1024 * 1024);

    const over = inspectBuildCacheBudget({
      projectRoot: repoRoot,
      devRoot: sandbox.devRoot,
      limits: { debug: 0.001, targetTotal: 0.0015, devTarget: 0.001, devRelay: 0.001, minFreeDriveD: 25 },
      freeDriveDGB: 12,
    });
    assert.equal(over.withinLimit, false);
    const keys = over.violations.map((v) => v.key).sort();
    assert.deepEqual(keys, ['debug', 'devRelay', 'devTarget', 'freeDriveD', 'targetTotal']);
  } finally {
    cleanupSandbox(sandbox, [linkedInsideTarget]);
  }
});
