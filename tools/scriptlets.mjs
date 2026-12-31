// Packs the scriptlets and replacement files of uBlock Origin into the form Brave's ad block engine reads. Brave does
// the same for its own browser (lib/adBlockRustUtils.js in brave/brave-core-crx-packager).
//
//     git clone --depth 1 https://github.com/brave/uBlock ublock
//     node tools/scriptlets.mjs ublock assets/ublock.json
//
// uBlock Origin is by Raymond Hill and contributors, GPL-3.0. So is the packed file.
import { readFileSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const [root, out] = process.argv.slice(2)
const load = (p) => import(pathToFileURL(resolve(root, 'src/js', p)).href)
const { builtinScriptlets } = await load('resources/scriptlets.js')
const redirects = (await load('redirect-resources.js')).default
const MIME = { js: 'application/javascript', gif: 'image/gif', png: 'image/png', html: 'text/html', css: 'text/css', txt: 'text/plain', json: 'application/json', mp3: 'audio/mp3', mp4: 'video/mp4', xml: 'text/xml' }

const files = []
for (const [name, info] of redirects) {
  const mime = MIME[name.split('.').pop()] ?? (name.startsWith('empty') ? 'text/plain' : null)
  // Files that take parameters are not supported by the engine. Brave leaves google-ima-dai.js out as well.
  if (info.params || name === 'google-ima-dai.js' || !mime) continue
  let raw = readFileSync(join(root, 'src/web_accessible_resources', name))
  if (mime.startsWith('text/') || mime === 'application/javascript') raw = Buffer.from(raw.toString('utf8').replaceAll('\r', ''))
  files.push({ name, aliases: [info.alias ?? []].flat(), kind: { mime }, content: raw.toString('base64') })
}
const scriptlets = builtinScriptlets.map((s) => ({
  name: s.name, aliases: s.aliases ?? [], kind: { mime: s.name.endsWith('.fn') ? 'fn/javascript' : 'application/javascript' },
  content: Buffer.from(s.fn.toString()).toString('base64'), dependencies: s.dependencies ?? [],
}))
writeFileSync(out, JSON.stringify([...files, ...scriptlets]))
console.log('files', files.length, '| scriptlets', scriptlets.length)
