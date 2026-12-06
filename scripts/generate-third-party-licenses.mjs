#!/usr/bin/env node
// Regenerate Lagun's bundled-dependency licence notices.
//
// The package set is the production dependency closure of the frontend bundle,
// read from frontend/package-lock.json. Versions, SPDX identifiers and licence
// texts come from the installed packages in frontend/node_modules. The result
// is written to frontend/public/THIRD_PARTY_LICENSES.txt (which Vite copies into
// static/) and mirrored to static/THIRD_PARTY_LICENSES.txt.
//
// Run it with `make licenses`; `--check` reports a stale file instead of writing.

import {
  existsSync,
  readFileSync,
  readdirSync,
  statSync,
  writeFileSync,
} from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const FRONTEND = path.join(REPO_ROOT, 'frontend')
const LOCKFILE = path.join(FRONTEND, 'package-lock.json')
const NODE_MODULES = path.join(FRONTEND, 'node_modules')
const BUNDLE_DIR = path.join(REPO_ROOT, 'static', 'assets')
const TEMPLATES = JSON.parse(
  readFileSync(path.join(REPO_ROOT, 'scripts', 'license-templates.json'), 'utf8'),
)
const OUTPUTS = [
  path.join(FRONTEND, 'public', 'THIRD_PARTY_LICENSES.txt'),
  path.join(REPO_ROOT, 'static', 'THIRD_PARTY_LICENSES.txt'),
]

const LICENCE_FILE_RE = /^(licen[cs]e|copying|notice)/i
const BUNDLE_SUFFIXES = new Set(['.js', '.mjs', '.css'])

const BUNDLE_MARKERS = {
  'react': 'react.production.min.js',
  'react-dom': 'react-dom.production.min.js',
  'scheduler': 'scheduler.production.min.js',
  'ag-grid-community': '"{version}"',
  'lucide-react': '@license lucide-react v{version} - ISC',
  'zustand': 'zustand persist middleware',
  'highlight.js': 'highlight.js/issues/',
  'react-syntax-highlighter': 'react-syntax-highlighter-line-number',
  '@codemirror/state': '@codemirror/state',
}

function die(message) {
  console.error(`error: ${message}`)
  process.exit(1)
}

/** Python's read_text() uses universal newlines; mirror that for stable output. */
function readText(file) {
  return readFileSync(file, 'utf8').replace(/\r\n?/g, '\n')
}

function loadClosure() {
  if (!existsSync(LOCKFILE)) {
    die(`${LOCKFILE} not found; run this from the repository root`)
  }
  const lock = JSON.parse(readFileSync(LOCKFILE, 'utf8'))
  const packages = lock.packages

  // npm resolution: the nearest node_modules directory, then walk up.
  function resolve(parent, dependency) {
    const candidates = []
    if (parent) {
      candidates.push(`${parent}/node_modules/${dependency}`)
      let current = parent
      while (current.includes('node_modules/')) {
        current = current.slice(0, current.lastIndexOf('node_modules/')).replace(/\/+$/, '')
        candidates.push(
          current ? `${current}/node_modules/${dependency}` : `node_modules/${dependency}`,
        )
      }
    } else {
      candidates.push(`node_modules/${dependency}`)
    }
    return candidates.find((candidate) =>
      Object.prototype.hasOwnProperty.call(packages, candidate),
    )
  }

  const closure = new Map()
  function visit(candidate) {
    if (closure.has(candidate)) return
    const entry = packages[candidate]
    closure.set(candidate, entry)
    const wanted = [
      ...Object.keys(entry.dependencies ?? {}),
      ...Object.keys(entry.optionalDependencies ?? {}),
    ]
    for (const dependency of Object.keys(entry.peerDependencies ?? {})) {
      if (!entry.peerDependenciesMeta?.[dependency]?.optional) {
        wanted.push(dependency)
      }
    }
    for (const dependency of wanted) {
      const found = resolve(candidate, dependency)
      if (found) visit(found)
    }
  }

  for (const dependency of Object.keys(packages[''].dependencies ?? {})) {
    const found = resolve('', dependency)
    if (found) visit(found)
  }

  return [...closure.entries()]
    .map(([lockPath, entry]) => ({
      name: lockPath.split('node_modules/').at(-1),
      version: String(entry.version ?? '?'),
      directory: path.join(FRONTEND, lockPath),
      entry,
    }))
    .sort((left, right) => {
      const leftName = left.name.toLowerCase()
      const rightName = right.name.toLowerCase()
      if (leftName < rightName) return -1
      if (leftName > rightName) return 1
      if (left.version < right.version) return -1
      if (left.version > right.version) return 1
      return 0
    })
}

function readLicenceText(directory) {
  if (!existsSync(directory) || !statSync(directory).isDirectory()) return null
  const files = readdirSync(directory, { withFileTypes: true })
    .filter((entry) => entry.isFile() && LICENCE_FILE_RE.test(entry.name))
    .map((entry) => entry.name)
    .sort((left, right) => {
      const leftName = left.toLowerCase()
      const rightName = right.toLowerCase()
      return leftName < rightName ? -1 : leftName > rightName ? 1 : 0
    })
  const blocks = []
  for (const file of files) {
    const text = readText(path.join(directory, file)).trim()
    if (!text) continue
    blocks.push(files.length === 1 ? text : `${file}:\n\n${text}`)
  }
  return blocks.length > 0 ? blocks.join('\n\n') : null
}

function declaredUrl(packageJson) {
  let repository = packageJson.repository
  if (repository && typeof repository === 'object') repository = repository.url
  const candidate =
    typeof repository === 'string' ? repository : packageJson.homepage
  if (typeof candidate !== 'string' || !candidate) return ''
  return candidate
    .trim()
    .replace(/^git\+/, '')
    .replace(/^git:\/\//, 'https://')
    .replace(/^github:/, 'https://github.com/')
    .replace(/\.git$/, '')
}

function licenceIdentifier(packageJson) {
  if (typeof packageJson.license === 'string' && packageJson.license) {
    return packageJson.license
  }
  const legacy = packageJson.licenses
  if (Array.isArray(legacy) && legacy.length > 0) {
    const first = legacy[0]
    if (first && typeof first === 'object' && first.type) return String(first.type)
    if (typeof first === 'string') return first
  }
  return 'unknown'
}

function renderEntry(name, version, directory) {
  const packageJson = JSON.parse(readText(path.join(directory, 'package.json')))
  const installed = String(packageJson.version ?? '')
  if (installed !== version) {
    die(
      `${name}: frontend/node_modules has ${installed || 'no version'} but the lockfile ` +
        `resolves ${version} - run \`cd frontend && npm ci\``,
    )
  }
  const identifier = licenceIdentifier(packageJson)
  let heading = `${name} ${version} -- ${identifier}`
  const url = declaredUrl(packageJson)
  if (url) heading += `\n${url}`

  let text = readLicenceText(directory)
  if (text === null) {
    let holder = packageJson.author
    if (holder && typeof holder === 'object') holder = holder.name
    if (identifier.toUpperCase().startsWith('MIT')) {
      text =
        'This package declares MIT in its package.json but its published tarball\n' +
        'contains no licence file. The canonical MIT text follows; the copyright\n' +
        'holder is the one the package declares.\n\n' +
        TEMPLATES.canonical_mit.split('{holder}').join(String(holder || name))
    } else if (identifier.toUpperCase().startsWith('CC0')) {
      text =
        'This package declares CC0-1.0 in its package.json but its published\n' +
        'tarball contains no licence file.\n\n' +
        TEMPLATES.canonical_cc0
    } else {
      die(`${name}: no licence file found and no canonical text for ${JSON.stringify(identifier)}`)
    }
  }

  const rule = '-'.repeat(80)
  return `${rule}\n${heading}\n${rule}\n${text.trim()}\n`
}

function bundleText() {
  if (!existsSync(BUNDLE_DIR) || !statSync(BUNDLE_DIR).isDirectory()) {
    console.error(`warning: ${BUNDLE_DIR} not found; skipping the bundle cross-check`)
    return ''
  }
  return readdirSync(BUNDLE_DIR, { withFileTypes: true })
    .filter((entry) => entry.isFile() && BUNDLE_SUFFIXES.has(path.extname(entry.name)))
    .map((entry) => entry.name)
    .sort()
    .map((file) => readText(path.join(BUNDLE_DIR, file)))
    .join('\n')
}

function verifyBundle(closure, text) {
  if (!text) return []
  const versions = new Map(closure.map(({ name, version }) => [name, version]))
  const confirmed = []
  for (const [name, marker] of Object.entries(BUNDLE_MARKERS)) {
    if (!versions.has(name)) {
      die(
        `bundle marker for ${JSON.stringify(name)} but the lockfile closure has no such package - ` +
          'a bundled dependency is missing from frontend/package-lock.json',
      )
    }
    const wanted = marker.split('{version}').join(versions.get(name))
    if (!text.includes(wanted)) {
      die(
        `${name} ${versions.get(name)}: ${JSON.stringify(wanted)} is not in ${BUNDLE_DIR} - ` +
          'the committed bundle was not built from frontend/package-lock.json; run `cd frontend && npm ci && npm run build`',
      )
    }
    confirmed.push(name)
  }
  return confirmed
}

/** Match Python textwrap.fill for the marker list. */
function wrap(text, width, indent) {
  const words = text.split(/\s+/).filter(Boolean)
  if (words.length === 0) return indent
  const lines = []
  let current = indent
  for (const word of words) {
    if (current === indent) {
      current += word
    } else if (current.length + 1 + word.length <= width) {
      current += ` ${word}`
    } else {
      lines.push(current)
      current = `${indent}${word}`
    }
  }
  lines.push(current)
  return lines.join('\n')
}

function render(closure, confirmed) {
  const markers = wrap(
    [...confirmed].sort().join(', ') || 'none',
    78,
    '    ',
  )
  const header = TEMPLATES.header
    .replaceAll('@@PRESERVED@@', TEMPLATES.preserved_sections)
    .replaceAll('@@TOTAL@@', String(closure.length))
    .replaceAll('@@CHECKED@@', String(confirmed.length))
    .replaceAll('@@MARKERS@@', markers)
  const entries = closure
    .map(({ name, version, directory }) => renderEntry(name, version, directory))
    .join('\n')
  return `${header}\n\n${entries}`
}

function main() {
  const check = process.argv.slice(2).includes('--check')
  const unknown = process.argv.slice(2).filter((argument) => argument !== '--check')
  if (unknown.length > 0) {
    die(`unrecognized argument: ${unknown[0]}`)
  }
  if (!existsSync(NODE_MODULES) || !statSync(NODE_MODULES).isDirectory()) {
    die(`${NODE_MODULES} is missing; run \`cd frontend && npm ci\` first`)
  }

  const closure = loadClosure()
  const document = render(closure, verifyBundle(closure, bundleText()))
  const stale = []
  for (const output of OUTPUTS) {
    const current = existsSync(output) ? readText(output) : null
    if (current === document) continue
    stale.push(output)
    if (!check) writeFileSync(output, document, 'utf8')
  }

  if (check) {
    if (stale.length > 0) {
      for (const output of stale) console.error(`stale: ${output}`)
      console.error('run `make licenses` and commit the result')
      return 1
    }
    console.log(`${closure.length} packages; notices up to date`)
    return 0
  }

  for (const output of OUTPUTS) {
    const state = stale.includes(output) ? 'updated' : 'unchanged'
    console.log(`${state}: ${path.relative(REPO_ROOT, output)}`)
  }
  console.log(`${closure.length} packages, ${[...document].length} bytes`)
  return 0
}

process.exitCode = main()
