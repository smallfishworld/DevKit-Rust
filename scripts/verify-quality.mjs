import { readFileSync, existsSync } from 'node:fs'
import { resolve } from 'node:path'
import { createHash } from 'node:crypto'

const root = resolve(import.meta.dirname, '..')

function sha256(file) {
  return createHash('sha256').update(readFileSync(file)).digest('hex')
}

// 1. 校验 DK Monogram 品牌资源完整性与 Tauri 图标一致性
const requiredAssets = [
  'resources/branding/app.svg',
  'resources/branding/mark.svg',
  'resources/branding/mark-mono.svg',
  'resources/branding/app-256.png',
  'resources/branding/app-512.png',
  'resources/branding/app-1024.png',
  'resources/branding/devkit.ico',
  'crates/src-tauri/icons/icon.png',
  'crates/src-tauri/icons/icon.ico'
]

for (const rel of requiredAssets) {
  const full = resolve(root, rel)
  if (!existsSync(full)) {
    console.error(`[FAIL] 缺少品牌图标资源: ${rel}`)
    process.exit(1)
  }
}

if (sha256(resolve(root, 'resources/branding/app-256.png')) !== sha256(resolve(root, 'crates/src-tauri/icons/icon.png'))) {
  console.error('[FAIL] crates/src-tauri/icons/icon.png 与 resources/branding/app-256.png 不一致')
  process.exit(1)
}
if (sha256(resolve(root, 'resources/branding/devkit.ico')) !== sha256(resolve(root, 'crates/src-tauri/icons/icon.ico'))) {
  console.error('[FAIL] crates/src-tauri/icons/icon.ico 与 resources/branding/devkit.ico 不一致')
  process.exit(1)
}
console.log('[OK] DK Monogram 品牌资源与 Tauri 图标一致性校验通过')

// 2. 校验双语 README 互链与 i18n 模块完整性
const readmeZh = readFileSync(resolve(root, 'README.md'), 'utf8')
const readmeEn = readFileSync(resolve(root, 'README.en.md'), 'utf8')
if (!readmeZh.includes('./README.en.md') || !readmeEn.includes('./README.md')) {
  console.error('[FAIL] README.md 与 README.en.md 缺少互链')
  process.exit(1)
}

const i18nIndex = readFileSync(resolve(root, 'frontend/src/renderer/src/i18n/index.ts'), 'utf8')
if (!i18nIndex.includes('zh-CN') || !i18nIndex.includes('en')) {
  console.error('[FAIL] i18n/index.ts 缺少 zh-CN 或 en 语言注册')
  process.exit(1)
}
console.log('[OK] 双语文档互链与 i18n 注册校验通过')
