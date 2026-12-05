/**
 * 文本 diff 引擎（主进程 diff:text、渲染端 Web Worker 与单测共用）：
 * - 支持 Patience Diff（默认）/ Myers O(ND) / Unaligned 与手动行对齐锚点（Align With）
 * - 支持细粒度空白、大小写、空行与自定义正则忽略规则
 * - 输出双栏对齐行（AlignRow），并提供词级（inlineSegs）与字符级（inlineCharSegs，用于 Line Details 底栏）行内高亮
 */
import * as jsdiff from 'diff'
import type { AlignRow, DiffOpts, InlineSeg, TextDiffRes } from './diff'
import { alignLines } from './patience'

/** 配对行内 diff 累计行数上限：超出后降级为整行高亮（防大改动大文件的病态开销） */
const INLINE_LIMIT = 4000

/** 编译用户自定义忽略正则；非法正则返回 null 不抛错 */
function compileIgnoreRegex(pattern?: string): RegExp | null {
  if (!pattern || !pattern.trim()) return null
  try {
    return new RegExp(pattern, 'g')
  } catch {
    return null
  }
}

/** 取原行用于展示，取归一化行用于比较 */
export function normalizeLine(line: string, opts: DiffOpts, compiledRe?: RegExp | null): string {
  let s = line
  const re = compiledRe !== undefined ? compiledRe : compileIgnoreRegex(opts.ignoreRegex)
  if (re) {
    re.lastIndex = 0
    s = s.replace(re, '')
  }
  if (opts.ignoreTrailingSpace !== false) s = s.replace(/\s+$/, '')
  if (opts.ignoreLeadingSpace) s = s.replace(/^\s+/, '')
  if (opts.ignoreSpace) s = s.replace(/\s+/g, '')
  if (opts.ignoreCase) s = s.toLowerCase()
  return s
}

const MINOR_OPTS: DiffOpts = { ignoreSpace: true, ignoreCase: true }

/** 忽略空白和大小写后是否相同（次要差异判定） */
function isMinorDiff(l: string, r: string, compiledRe: RegExp | null): boolean {
  return normalizeLine(l, MINOR_OPTS, compiledRe) === normalizeLine(r, MINOR_OPTS, compiledRe)
}

export function textDiff(a: string, b: string, opts: DiffOpts): TextDiffRes {
  const aLines = splitLines(a)
  const bLines = splitLines(b)
  const compiledRe = compileIgnoreRegex(opts.ignoreRegex)
  const aNorm = aLines.map((l) => normalizeLine(l, opts, compiledRe))
  const bNorm = bLines.map((l) => normalizeLine(l, opts, compiledRe))

  const chunks = alignLines(aNorm, bNorm, opts.algo ?? 'patience', opts.anchors)

  const rows: AlignRow[] = []
  let add = 0
  let del = 0
  let same = 0
  let minor = 0
  let block = -1
  let inlineUsed = 0

  for (const ch of chunks) {
    if (ch.kind === 'equal') {
      const len = ch.aEnd - ch.aStart
      for (let k = 0; k < len; k += 1) {
        const ai = ch.aStart + k
        const bi = ch.bStart + k
        rows.push({
          op: 'same',
          block: null,
          left: { no: ai + 1, segs: [{ text: aLines[ai], changed: false }] },
          right: { no: bi + 1, segs: [{ text: bLines[bi], changed: false }] }
        })
        same += 1
      }
      continue
    }

    // diff 或强制锚点（anchor）
    block += 1
    const delLen = ch.aEnd - ch.aStart
    const addLen = ch.bEnd - ch.bStart
    const paired = Math.min(delLen, addLen)

    for (let k = 0; k < paired; k += 1) {
      const lText = aLines[ch.aStart + k]
      const rText = bLines[ch.bStart + k]
      const isMinor = !opts.ignoreSpace && !opts.ignoreCase && isMinorDiff(lText, rText, compiledRe)
      let leftSegs: InlineSeg[]
      let rightSegs: InlineSeg[]
      if (inlineUsed < INLINE_LIMIT) {
        inlineUsed += 1
        leftSegs = inlineSegs(lText, rText, opts)
        rightSegs = inlineSegs(rText, lText, opts)
      } else {
        leftSegs = [{ text: lText, changed: true }]
        rightSegs = [{ text: rText, changed: true }]
      }
      if (isMinor) minor += 1
      rows.push({
        op: isMinor ? 'minor' : 'changed',
        block,
        left: { no: ch.aStart + k + 1, segs: leftSegs },
        right: { no: ch.bStart + k + 1, segs: rightSegs }
      })
    }

    for (let k = paired; k < delLen; k += 1) {
      const lText = aLines[ch.aStart + k]
      const blankMinor = !!opts.ignoreBlankLines && lText.trim() === ''
      if (blankMinor) minor += 1
      rows.push({
        op: blankMinor ? 'minor' : 'only-left',
        block,
        left: { no: ch.aStart + k + 1, segs: [{ text: lText, changed: !blankMinor }] }
      })
    }

    for (let k = paired; k < addLen; k += 1) {
      const rText = bLines[ch.bStart + k]
      const blankMinor = !!opts.ignoreBlankLines && rText.trim() === ''
      if (blankMinor) minor += 1
      rows.push({
        op: blankMinor ? 'minor' : 'only-right',
        block,
        right: { no: ch.bStart + k + 1, segs: [{ text: rText, changed: !blankMinor }] }
      })
    }

    del += delLen
    add += addLen
  }

  return {
    rows,
    blocks: block + 1,
    add,
    del,
    same,
    minor,
    identical: add === 0 && del === 0
  }
}

/**
 * 行内（词级）差异：jsdiff diffWords。
 * ignoreCase 时先 lower 再切、按片段长度 slice 回原文（保住原始大小写显示）；
 * 变长大小写映射（如 İ→i̇）会导致长度错位——退化整行高亮。
 */
export function inlineSegs(left: string, right: string, opts: DiffOpts): InlineSeg[] {
  const L = opts.ignoreCase ? left.toLowerCase() : left
  const R = opts.ignoreCase ? right.toLowerCase() : right
  if (L.length !== left.length || R.length !== right.length) {
    return [{ text: left, changed: true }]
  }
  const words = jsdiff.diffWords(L, R)
  const segs: InlineSeg[] = []
  let offset = 0
  for (const w of words) {
    if (w.added) continue
    const text = left.slice(offset, offset + w.value.length)
    segs.push({ text, changed: !!w.removed })
    offset += w.value.length
  }
  return segs
}

/**
 * 行内字符级对齐（对标 Beyond Compare 底部 Line Details 窗格）：
 * 返回左/右两侧等长对齐的字符段（缺位以空白占位对齐），便于逐字符定位细微差异。
 */
export interface LineDetailResult {
  left: InlineSeg[]
  right: InlineSeg[]
}

export function inlineCharDetails(left: string, right: string, ignoreCase = false): LineDetailResult {
  if (left.length + right.length > 8000) {
    // 超长单行退化为整体展示，避免浏览器卡顿
    return {
      left: [{ text: left, changed: left !== right }],
      right: [{ text: right, changed: left !== right }]
    }
  }
  const L = ignoreCase ? left.toLowerCase() : left
  const R = ignoreCase ? right.toLowerCase() : right
  const safeSlice = L.length === left.length && R.length === right.length
  const parts = jsdiff.diffChars(L, R)
  const outL: InlineSeg[] = []
  const outR: InlineSeg[] = []
  let offL = 0
  let offR = 0
  for (const p of parts) {
    if (p.removed) {
      const txt = safeSlice ? left.slice(offL, offL + p.value.length) : p.value
      outL.push({ text: txt, changed: true })
      offL += p.value.length
    } else if (p.added) {
      const txt = safeSlice ? right.slice(offR, offR + p.value.length) : p.value
      outR.push({ text: txt, changed: true })
      offR += p.value.length
    } else {
      const txtL = safeSlice ? left.slice(offL, offL + p.value.length) : p.value
      const txtR = safeSlice ? right.slice(offR, offR + p.value.length) : p.value
      outL.push({ text: txtL, changed: false })
      outR.push({ text: txtR, changed: false })
      offL += p.value.length
      offR += p.value.length
    }
  }
  return { left: outL, right: outR }
}

/** 拆分行为整行数组（保留空行：空串也算一行） */
export function splitLines(text: string): string[] {
  if (text.length === 0) return []
  const lines = text.split(/\r\n|\r|\n/)
  // 以换行结尾时，jsdiff 会把末尾空串当成额外一行，导致多一行——修剪掉
  if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop()
  return lines
}
