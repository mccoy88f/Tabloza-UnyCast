import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { arch, env, execPath, platform, report } from 'node:process';

const npmDirectory = resolve(import.meta.dirname, '..');
const root = resolve(npmDirectory, '..');
const manifest = JSON.parse(readFileSync(join(npmDirectory, 'package.json'), 'utf8'));
const targets = {
  'aarch64-apple-darwin': ['darwin', 'arm64'],
  'x86_64-apple-darwin': ['darwin', 'x64'],
  'aarch64-pc-windows-msvc': ['win32', 'arm64'],
  'x86_64-pc-windows-msvc': ['win32', 'x64'],
  'aarch64-unknown-linux-gnu': ['linux', 'arm64', 'glibc'],
  'x86_64-unknown-linux-gnu': ['linux', 'x64', 'glibc'],
  'aarch64-unknown-linux-musl': ['linux', 'arm64', 'musl'],
  'x86_64-unknown-linux-musl': ['linux', 'x64', 'musl'],
};
const host = execFileSync('rustc', ['-vV'], { cwd: root, encoding: 'utf8' })
  .match(/^host: (\S+)$/m)?.[1];
const target = process.argv[2] ?? host;
if (!Object.hasOwn(targets, target)) {
  throw new Error('Unsupported Rust target ' + target);
}
const [os, cpu, libc] = targets[target];
const suffix = [os, cpu, libc === 'glibc' ? 'gnu' : libc].filter(Boolean).join('-');
const name = manifest.name + '-' + suffix;
if (manifest.optionalDependencies[name] !== manifest.version) {
  throw new Error('Missing matching optional dependency ' + name);
}
if (!env.npm_execpath) {
  throw new Error('Run using npm --prefix npm run artifacts');
}

const cargoTarget = join(root, 'target', 'npm', 'build');
const artifacts = join(root, 'target', 'npm', 'artifacts', target);
const npmEnv = { ...env, npm_config_cache: join(root, 'target', 'npm', 'cache') };
mkdirSync(artifacts, { recursive: true });
const buildEnv = { ...env };
if (libc === 'musl') {
  buildEnv.RUSTFLAGS = [env.RUSTFLAGS, '-C target-feature=-crt-static'].filter(Boolean).join(' ');
}
execFileSync('cargo', [
  'build', '--locked', '--release', '--package', 'unycast-node',
  '--target', target, '--target-dir', cargoTarget,
], { cwd: root, env: buildEnv, stdio: 'inherit' });

const binary = {
  darwin: 'libunycast_node.dylib',
  win32: 'unycast_node.dll',
  linux: 'libunycast_node.so',
}[os];
const staging = mkdtempSync(join(artifacts, 'native-'));
try {
  copyFileSync(join(cargoTarget, target, 'release', binary), join(staging, 'unycast.node'));
  copyFileSync(join(npmDirectory, 'LICENSE'), join(staging, 'LICENSE'));
  copyFileSync(join(root, 'THIRD_PARTY_LICENSES.txt'), join(staging, 'THIRD_PARTY_LICENSES.txt'));
  writeFileSync(join(staging, 'package.json'), JSON.stringify({
    name,
    version: manifest.version,
    description: 'Native UnyCast addon for ' + suffix,
    license: manifest.license,
    engines: manifest.engines,
    os: [os],
    cpu: [cpu],
    ...(libc ? { libc: [libc] } : {}),
    main: 'unycast.node',
    files: ['unycast.node', 'THIRD_PARTY_LICENSES.txt'],
  }, null, 2) + '\n');

  for (const directory of [staging, npmDirectory]) {
    execFileSync(execPath, [
      env.npm_execpath, 'pack', directory, '--ignore-scripts', '--pack-destination', artifacts,
    ], { cwd: root, env: npmEnv, stdio: 'inherit' });
  }

  const runtimeLibc = platform === 'linux'
    ? (report.getReport().header.glibcVersionRuntime ? 'glibc' : 'musl')
    : undefined;
  if (platform === os && arch === cpu && runtimeLibc === libc) {
    const smoke = join(staging, 'smoke');
    mkdirSync(smoke);
    writeFileSync(join(smoke, 'package.json'), '{"private":true}\n');
    const archive = (packageName) => join(artifacts,
      packageName.replace(/^@/, '').replace('/', '-') + '-' + manifest.version + '.tgz');
    execFileSync(execPath, [
      env.npm_execpath, 'install', '--ignore-scripts', '--no-audit', '--no-fund',
      '--offline', archive(manifest.name), archive(name),
    ], { cwd: smoke, env: npmEnv, stdio: 'inherit' });
    for (const filename of ['smoke.test.cjs', 'smoke.test.mjs']) {
      copyFileSync(join(npmDirectory, 'test', filename), join(smoke, filename));
    }
    execFileSync(execPath, ['--test', 'smoke.test.cjs', 'smoke.test.mjs'], {
      cwd: smoke, stdio: 'inherit',
    });
  } else if (env.CI) {
    throw new Error('The CI runtime cannot test the native addon for ' + target);
  }
} finally {
  rmSync(staging, { recursive: true, force: true });
}
