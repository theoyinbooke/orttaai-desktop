#!/usr/bin/env node
// Deterministic Tauri v2 updater manifest generator.
//
// Why this exists:
// Running tauri-action across a parallel matrix races on the shared `latest.json`
// on GitHub Releases (each leg read-modify-writes it; last writer wins and drops
// other platforms). Instead, each platform builds & signs locally (`npx tauri build`)
// and uploads its bundles + `.sig` files as workflow artifacts; `publish-release`
// downloads all platforms and runs this script once to emit a complete, validated
// `latest.json` before publishing the release atomically.

import fs from 'node:fs';
import path from 'node:path';

function parseArgs(argv) {
  const args = {};
  for (let i = 0; i < argv.length; i++) {
    const key = argv[i];
    if (!key.startsWith('--')) {
      throw new Error(`Unexpected positional argument: ${key}`);
    }
    const name = key.slice(2);
    const val = argv[++i];
    if (val === undefined || val.startsWith('--')) {
      throw new Error(`Missing value for --${name}`);
    }
    args[name] = val;
  }
  return args;
}

function walkFiles(dir) {
  const found = new Map();
  function visit(current) {
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        visit(full);
      } else if (entry.isFile()) {
        if (found.has(entry.name)) {
          throw new Error(
            `Duplicate artifact filename "${entry.name}":\n  1) ${found.get(entry.name)}\n  2) ${full}`
          );
        }
        found.set(entry.name, full);
      }
    }
  }
  visit(dir);
  return found;
}

function requireSignedBundle(files, bundleName) {
  const bundlePath = files.get(bundleName);
  if (!bundlePath) {
    throw new Error(`Missing required bundle: ${bundleName}`);
  }
  const sigName = `${bundleName}.sig`;
  const sigPath = files.get(sigName);
  if (!sigPath) {
    throw new Error(`Missing required updater signature: ${sigName}`);
  }
  const signature = fs.readFileSync(sigPath, 'utf8').trim();
  if (!signature) {
    throw new Error(`Empty updater signature file: ${sigPath}`);
  }
  return { bundleName, signature };
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const version = args.version;
  const repo = args.repo;
  const artifactsDir = args['artifacts-dir'];
  const outputPath = args.output;
  const tag = args.tag || (version ? `v${version}` : undefined);
  const notesFile = args['notes-file'];
  const pubDate = args['pub-date'] || new Date().toISOString();

  if (!version || !repo || !artifactsDir || !outputPath) {
    throw new Error(
      'Usage: merge-latest-json.mjs --version <X.Y.Z> --repo <owner/repo> --artifacts-dir <dir> --output <path> [--tag vX.Y.Z] [--notes-file <path>] [--pub-date <ISO>]'
    );
  }

  if (!fs.existsSync(artifactsDir)) {
    throw new Error(`Artifacts directory does not exist: ${artifactsDir}`);
  }

  const files = walkFiles(artifactsDir);

  let notes = 'Download the installer for your platform below.';
  if (notesFile && fs.existsSync(notesFile)) {
    const content = fs.readFileSync(notesFile, 'utf8').trim();
    if (content) {
      notes = content;
    }
  }

  // Exact platform keys and filenames expected by Tauri v2's updater plugin.
  // Verified against the live v1.26.0 latest.json emitted by tauri-action.
  const bundles = {
    arm64Nsis: `Orttaai_${version}_arm64-setup.exe`,
    linuxAppImage: `Orttaai_${version}_amd64.AppImage`,
    linuxDeb: `Orttaai_${version}_amd64.deb`,
    linuxRpm: `Orttaai-${version}-1.x86_64.rpm`,
    winX64Msi: `Orttaai_${version}_x64_en-US.msi`,
    winX64Nsis: `Orttaai_${version}_x64-setup.exe`,
  };

  let resolved;
  try {
    resolved = Object.fromEntries(
      Object.entries(bundles).map(([key, filename]) => [
        key,
        requireSignedBundle(files, filename),
      ])
    );
  } catch (err) {
    const available = [...files.keys()].sort();
    throw new Error(
      `${err.message}\nFound files in ${artifactsDir} (${available.length}):\n  ${available.join('\n  ') || '(none)'}`
    );
  }

  const baseUrl = `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}`;
  const entry = ({ bundleName, signature }) => ({
    signature,
    url: `${baseUrl}/${encodeURIComponent(bundleName)}`,
  });

  const manifest = {
    version,
    notes,
    pub_date: pubDate,
    platforms: {
      'windows-aarch64': entry(resolved.arm64Nsis),
      'windows-aarch64-nsis': entry(resolved.arm64Nsis),
      'linux-x86_64': entry(resolved.linuxAppImage),
      'linux-x86_64-appimage': entry(resolved.linuxAppImage),
      'linux-x86_64-deb': entry(resolved.linuxDeb),
      'linux-x86_64-rpm': entry(resolved.linuxRpm),
      'windows-x86_64': entry(resolved.winX64Msi),
      'windows-x86_64-msi': entry(resolved.winX64Msi),
      'windows-x86_64-nsis': entry(resolved.winX64Nsis),
    },
  };

  fs.mkdirSync(path.dirname(path.resolve(outputPath)), { recursive: true });
  fs.writeFileSync(outputPath, `${JSON.stringify(manifest, null, 2)}\n`, 'utf8');
  console.log(
    `Wrote ${outputPath} for ${tag} (${Object.keys(manifest.platforms).length} platform keys).`
  );
}

main();
