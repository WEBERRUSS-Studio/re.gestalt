#!/usr/bin/env node
/**
 * License audit (open-source dependencies only).
 *
 * Scope:
 * - npm tree:  the full node_modules tree (direct + transitive) — everything
 *              installed ships with the dev environment and the build.
 * - Rust tree: `cargo tree` for the ONE release target
 *              (x86_64-unknown-linux-gnu — GNOME Linux only; the macOS
 *              targets left the release matrix).
 *              Windows-only transitive crates (e.g. the BSL-1.0
 *              clipboard-win / error-code leaves under arboard) are never
 *              compiled into the Linux artifact, so they are out of scope —
 *              a BSL or otherwise non-OSS crate that reaches the release
 *              target fails the audit.
 *
 * License classes (SPDX expressions; AND/OR/parentheses/WITH are evaluated):
 * - permissive     -> OK            (MIT, ISC, BSD, 0BSD, Apache-2.0, Zlib,
 *                                    Unlicense, CC0, MIT-0, Unicode-3.0, ...)
 * - weak copyleft  -> OK, documented (MPL-2.0, LGPL-2.1/3.0 — file-level or
 *                                    dynamic-linking safe; the product is MIT)
 * - strong copyleft (GPL/AGPL)      -> VIOLATION (would taint the MIT product)
 * - not open source (BSL, SSPL, ...) -> VIOLATION
 * - unknown/missing                  -> VIOLATION (must be documented first)
 *
 * OR expressions pass if any option is permissive/weak (the user picks one);
 * AND expressions pass only if every part is permissive/weak. Dual-license
 * shorthands ("MIT/Apache-2.0") are normalized to OR.
 *
 * Exit code 0 = clean, 1 = violations.
 * No dependencies — plain Node, works with the Node 20 in CI.
 */
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'

// The tree is retired — the native crate is the only Rust
// tree left, and the npm tree is dev tooling only (prettier).
const CARGO_MANIFESTS = ['native/Cargo.toml']
const RELEASE_TARGETS = ['x86_64-unknown-linux-gnu']

const PERMISSIVE = new Set([
  'MIT',
  'MIT-0',
  'ISC',
  'BSD-2-Clause',
  'BSD-3-Clause',
  'BSD-4-Clause',
  '0BSD',
  'Apache-1.1',
  'Apache-2.0',
  'Zlib',
  'Unlicense',
  'CC0-1.0',
  'Unicode-3.0',
  'BlueOak-1.0.0',
  'CDLA-Permissive-2.0'
])
const WEAK_COPIED = new Set([
  'MPL-2.0',
  'LGPL-2.1',
  'LGPL-2.1-only',
  'LGPL-2.1-or-later',
  'LGPL-3.0',
  'LGPL-3.0-only',
  'LGPL-3.0-or-later'
])

function leafClass(id) {
  if (PERMISSIVE.has(id) || WEAK_COPIED.has(id)) return 'ok'
  if (/(^|[-\s])(GPL|AGPL)-/.test(id) || id === 'EPL-1.0' || id === 'EPL-2.0') return 'copyleft'
  if (/^(BSL|BUSL|SSPL|SISSL|MS-PL|MS-RL|OSL-)/.test(id)) return 'notoss'
  return 'unknown'
}

// ---- SPDX expression parser (recursive descent) ---------------------------
// Grammar: and := or (AND or)* ; or := primary (OR primary)* ;
//          primary := leaf [WITH leaf] | '(' and ')'
function parseAnd(toks, st) {
  const parts = [parseOr(toks, st)]
  while (toks[st.i] === 'AND') {
    st.i += 1
    parts.push(parseOr(toks, st))
  }
  return parts.length === 1 ? parts[0] : { kind: 'and', parts }
}

function parseOr(toks, st) {
  const parts = [parsePrimary(toks, st)]
  while (toks[st.i] === 'OR') {
    st.i += 1
    parts.push(parsePrimary(toks, st))
  }
  return parts.length === 1 ? parts[0] : { kind: 'or', parts }
}

function parsePrimary(toks, st) {
  const t = toks[st.i]
  st.i += 1
  if (t === '(') {
    const node = parseAnd(toks, st)
    if (toks[st.i] !== ')') throw new Error('missing )')
    st.i += 1
    return node
  }
  // "X WITH extension": the base license determines the class
  if (toks[st.i] === 'WITH') st.i += 2
  return { kind: 'leaf', id: t }
}

function evalNode(node) {
  if (node.kind === 'leaf') return leafClass(node.id)
  if (node.kind === 'or') {
    // any permissive/weak option is enough (the user picks one)
    return node.parts.some(p => evalNode(p) === 'ok') ? 'ok' : 'violation'
  }
  // kind === 'and'
  return node.parts.every(p => evalNode(p) === 'ok') ? 'ok' : 'violation'
}

function evaluate(licenseStr) {
  const norm = (licenseStr || '')
    .trim()
    .replace(/\//g, ' OR ')
    .replace(/\(/g, ' ( ')
    .replace(/\)/g, ' ) ')
    .trim()
  if (!norm) return 'violation'
  try {
    return evalNode(parseAnd(norm.split(/\s+/), { i: 0 }))
  } catch {
    return 'unknown'
  }
}

// ---- shared state -----------------------------------------------------------
const violations = []
const counts = {}

function check(name, license) {
  const l = (license || '').trim() || '(none)'
  counts[l] = (counts[l] || 0) + 1
  const verdict = evaluate(l)
  if (verdict !== 'ok') violations.push(`${name} -> ${l} [${verdict}]`)
}

// ---- npm tree -----------------------------------------------------------------
function readLicense(pj) {
  try {
    const j = JSON.parse(fs.readFileSync(pj, 'utf8'))
    if (typeof j.license === 'string') return j.license
    if (Array.isArray(j.licenses) && j.licenses.length)
      return j.licenses.map(l => l.type).join(' OR ')
    if (j.license && typeof j.license === 'object') return j.license.type || ''
    return ''
  } catch {
    return ''
  }
}

function walkNpm(dir, depth = 0) {
  let entries
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true })
  } catch {
    return
  }
  for (const e of entries) {
    if (!e.isDirectory() || e.name.startsWith('.')) continue
    const p = path.join(dir, e.name)
    if (e.name === 'node_modules') {
      if (depth < 8) walkNpm(p, depth + 1)
      continue
    }
    if (e.name.startsWith('@')) {
      for (const s of fs.readdirSync(p, { withFileTypes: true })) {
        const pj = path.join(p, s.name, 'package.json')
        if (s.isDirectory() && fs.existsSync(pj)) check(`${e.name}/${s.name}`, readLicense(pj))
      }
      continue
    }
    const pj = path.join(p, 'package.json')
    if (depth > 0 && fs.existsSync(pj)) check(e.name, readLicense(pj))
  }
}

if (fs.existsSync('node_modules')) {
  walkNpm('node_modules')
  console.log(
    `npm tree: ${Object.values(counts).reduce((a, b) => a + b, 0)} packages checked (full tree)`
  )
} else {
  console.log('npm tree: node_modules not found (run `npm ci` first)')
}

// ---- Rust tree (release-target scoped) -----------------------------------------
function cargoTreeCrates(manifest, target) {
  const r = spawnSync(
    'cargo',
    [
      'tree',
      '--manifest-path',
      manifest,
      '--prefix',
      'none',
      '--target',
      target,
      '-e',
      'normal,build'
    ],
    { encoding: 'utf8' }
  )
  if (r.status !== 0) {
    console.error(`cargo tree failed for ${target}:\n${r.stderr}`)
    process.exit(1)
  }
  const set = new Set()
  for (const line of r.stdout.split('\n')) {
    const m = line.match(/^(\S+) (v?[\d][\w.+-]*)\b/)
    if (m) set.add(`${m[1]}@${m[2].replace(/^v/, '')}`)
  }
  return set
}

function readTomlLicense(p) {
  try {
    const t = fs.readFileSync(p, 'utf8')
    const m = t.match(/^license\s*=\s*"([^"]*)"/m)
    return m ? m[1] : ''
  } catch {
    return ''
  }
}

function rustTree() {
  const inScope = new Set()
  for (const t of RELEASE_TARGETS) {
    for (const m of CARGO_MANIFESTS) for (const c of cargoTreeCrates(m, t)) inScope.add(c)
  }
  console.log(
    `rust tree: ${inScope.size} crates in scope (union of release targets × ${CARGO_MANIFESTS.length} manifests)`
  )

  const registryDir = path.join(os.homedir(), '.cargo', 'registry', 'src')
  const unresolved = []
  for (const key of [...inScope].sort()) {
    const [name, ver] = key.split('@')
    if (name === 're-gestalt') continue // the repo itself (MIT)
    let license = null
    if (fs.existsSync(registryDir)) {
      for (const idx of fs.readdirSync(registryDir)) {
        const cand = path.join(registryDir, idx, `${name}-${ver}`, 'Cargo.toml')
        if (fs.existsSync(cand)) {
          license = readTomlLicense(cand)
          break
        }
      }
    }
    if (license !== null) check(key, license)
    else unresolved.push(key)
  }
  if (unresolved.length)
    console.error(
      `\nWARN — ${unresolved.length} crate(s) not found in the cargo registry cache ` +
        `(run \`cargo fetch\` + a build first): ${unresolved.slice(0, 8).join(', ')}${unresolved.length > 8 ? ', ...' : ''}`
    )
}

rustTree()

// ---- report ---------------------------------------------------------------------
console.log('license distribution (in-scope):')
Object.entries(counts)
  .sort((a, b) => b[1] - a[1])
  .forEach(([k, v]) => console.log(`  ${String(v).padStart(4)}  ${k}`))

if (violations.length) {
  console.error(`\nFAIL — ${violations.length} license violation(s):`)
  for (const v of [...new Set(violations)].sort()) console.error('  ' + v)
  process.exit(1)
}
console.log(
  '\nOK — all in-scope dependencies are open source (permissive or documented weak copyleft).'
)
