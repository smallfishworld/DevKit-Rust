/**
 * 超大日志分析器共享类型与纯逻辑（主进程、渲染端与单测共用）
 * - Klogg 风格布尔组合查询（AND / OR / NOT / 引号短语）与正则查询
 * - 嵌入式常见时间戳提取（DevKit [HH:MM:SS.mmm]、ISO8601、dmesg [  12.345678]）与耗时差计算
 * - 多规则关键词高亮配置与匹配
 */
import type { DiffEncoding } from './diff'

export interface LogLineItem {
  /** 1-based 原始行号 */
  lineNo: number
  text: string
}

export interface LogOpenReq {
  path: string
  encoding?: DiffEncoding
}

export interface LogOpenRes {
  ok: boolean
  path: string
  size: number
  totalLines: number
  encoding: string
  mtimeMs: number
  error?: string
}

export interface LogSliceReq {
  /** 1-based 起始行号 */
  startLine: number
  count: number
}

export interface LogSliceRes {
  ok: boolean
  lines: LogLineItem[]
  totalLines: number
  error?: string
}

export interface LogBatchReq {
  lineNos: number[]
}

export interface LogFilterReq {
  query: string
  isRegex: boolean
  caseSensitive: boolean
  maxMatches?: number
}

export interface LogFilterRes {
  ok: boolean
  matches: number[]
  truncated: boolean
  elapsedMs: number
  error?: string
}

export interface LogRecentItem {
  path: string
  name: string
  source: 'serial' | 'ssh' | 'file'
  size: number
  mtimeMs: number
}

export type StyleSlotId = 1 | 2 | 3 | 4 | 5

export interface StyleSlotDef {
  id: StyleSlotId
  color: string
  bg: string
  border: string
}

/** Notepad++ 风格 5 组高对比词级高亮槽位 */
export const LOG_STYLE_SLOTS: readonly StyleSlotDef[] = [
  { id: 1, color: '#7dd3fc', bg: 'rgba(56, 189, 248, 0.28)', border: 'rgba(56, 189, 248, 0.65)' },
  { id: 2, color: '#86efac', bg: 'rgba(74, 222, 128, 0.28)', border: 'rgba(74, 222, 128, 0.65)' },
  { id: 3, color: '#fde047', bg: 'rgba(250, 204, 21, 0.30)', border: 'rgba(250, 204, 21, 0.70)' },
  { id: 4, color: '#d8b4fe', bg: 'rgba(192, 132, 252, 0.30)', border: 'rgba(192, 132, 252, 0.70)' },
  { id: 5, color: '#fda4af', bg: 'rgba(251, 113, 133, 0.30)', border: 'rgba(251, 113, 133, 0.70)' }
] as const

export interface StyleTokenMark {
  text: string
  slot: StyleSlotId
}

export interface InlineHighlightMatcher {
  re: RegExp
  priority: number
  className?: string
  style?: Record<string, string>
}

export interface LogTextSegment {
  text: string
  className?: string
  style?: Record<string, string>
}

export function escapeRegexLiteral(str: string): string {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

/** 从统一搜索/过滤表达式提取需要内联高亮的正向词条正则列表 */
export function buildSearchHighlightRegexes(
  query: string,
  isRegex: boolean,
  caseSensitive: boolean,
  wholeWord: boolean
): RegExp[] {
  const q = query.trim()
  if (!q) return []
  const flags = caseSensitive ? 'g' : 'gi'
  if (isRegex) {
    try {
      const src = wholeWord ? `\\b(?:${q})\\b` : q
      return [new RegExp(src, flags)]
    } catch {
      return []
    }
  }
  const branches = splitOutsideQuotes(q, /\s+(?:OR|\|\||\|)\s+/i)
  const terms: string[] = []
  for (const branch of branches) {
    const toks = tokenizeAndBranch(branch.trim())
    let nextNeg = false
    for (const tok of toks) {
      const upper = tok.toUpperCase()
      if (upper === 'AND' || tok === '&&') continue
      if (upper === 'NOT' || tok === '!') {
        nextNeg = !nextNeg
        continue
      }
      let raw = tok
      let neg = nextNeg
      nextNeg = false
      if (!raw.startsWith('"') && (raw.startsWith('!') || raw.startsWith('-')) && raw.length > 1) {
        neg = !neg
        raw = raw.slice(1)
      }
      if (raw.startsWith('"') && raw.endsWith('"') && raw.length >= 2) {
        raw = raw.slice(1, -1)
      }
      if (!neg && raw && !terms.includes(raw)) terms.push(raw)
    }
  }
  const out: RegExp[] = []
  for (const term of terms) {
    try {
      const esc = escapeRegexLiteral(term)
      out.push(new RegExp(wholeWord ? `\\b${esc}\\b` : esc, flags))
    } catch {
      /* ignore */
    }
  }
  return out
}

/** 将单行日志按优先级切分为非重叠的词级内联高亮片段（支持多样式同存） */
export function tokenizeLogLine(text: string, matchers: InlineHighlightMatcher[]): LogTextSegment[] {
  if (!text || matchers.length === 0) return [{ text }]
  interface Span {
    start: number
    end: number
    priority: number
    className?: string
    style?: Record<string, string>
  }
  const spans: Span[] = []
  for (const m of matchers) {
    m.re.lastIndex = 0
    let hit: RegExpExecArray | null
    let guard = 0
    while ((hit = m.re.exec(text)) !== null && guard < 120) {
      guard += 1
      if (hit[0].length === 0) {
        m.re.lastIndex += 1
        continue
      }
      spans.push({
        start: hit.index,
        end: hit.index + hit[0].length,
        priority: m.priority,
        className: m.className,
        style: m.style
      })
    }
  }
  if (spans.length === 0) return [{ text }]

  // 优先级高者优先，同优先级靠前/更长者优先
  spans.sort((a, b) => b.priority - a.priority || a.start - b.start || b.end - a.end)
  const accepted: Span[] = []
  for (const s of spans) {
    let overlaps = false
    for (const a of accepted) {
      if (s.start < a.end && s.end > a.start) {
        overlaps = true
        break
      }
    }
    if (!overlaps) accepted.push(s)
  }
  accepted.sort((a, b) => a.start - b.start)

  const segments: LogTextSegment[] = []
  let pos = 0
  for (const s of accepted) {
    if (s.start > pos) segments.push({ text: text.slice(pos, s.start) })
    segments.push({ text: text.slice(s.start, s.end), className: s.className, style: s.style })
    pos = s.end
  }
  if (pos < text.length) segments.push({ text: text.slice(pos) })
  return segments
}

/** 未显式划词时，从行文本与字符位置提取光标下的标识符/词元 */
export function extractWordAtOffset(line: string, offset: number): string {
  if (!line || offset < 0 || offset > line.length) return ''
  const isWord = (ch: string) => /[\w.\-:/@]/.test(ch)
  let l = offset
  let r = offset
  if (l === line.length || !isWord(line[l])) {
    if (l > 0 && isWord(line[l - 1])) l -= 1
    else return ''
  }
  while (l > 0 && isWord(line[l - 1])) l -= 1
  while (r < line.length && isWord(line[r])) r += 1
  return line.slice(l, r).trim()
}

export interface HighlightRule {
  id: string
  pattern: string
  color: string
  bg: string
  enabled: boolean
  isRegex?: boolean
}

export const DEFAULT_HIGHLIGHT_RULES: HighlightRule[] = [
  { id: 'err', pattern: 'ERROR|FATAL|PANIC|ASSERT|CRASH|FAIL', color: '#ff7b72', bg: 'rgba(229,83,75,0.16)', enabled: true, isRegex: true },
  { id: 'warn', pattern: 'WARN|WARNING|TIMEOUT|RETRY', color: '#e3b341', bg: 'rgba(210,153,34,0.14)', enabled: true, isRegex: true },
  { id: 'tx', pattern: '\\[TX\\]|>>>', color: '#58a6ff', bg: 'rgba(88,166,255,0.12)', enabled: true, isRegex: true },
  { id: 'ok', pattern: 'BOOT|READY|CONNECTED|PASS', color: '#7ee787', bg: 'rgba(63,185,80,0.12)', enabled: true, isRegex: true }
]

/** 将布尔查询或正则编译为行匹配函数 */
export function compileLogQuery(
  query: string,
  isRegex: boolean,
  caseSensitive: boolean
): { ok: true; match: (line: string) => boolean } | { ok: false; error: string } {
  const q = query.trim()
  if (!q) return { ok: true, match: () => true }

  if (isRegex) {
    try {
      const re = new RegExp(q, caseSensitive ? '' : 'i')
      return { ok: true, match: (line) => re.test(line) }
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : String(err) }
    }
  }

  // Klogg 风格布尔表达式解析：支持 OR / || 分支，每个分支内支持 AND / && 与 NOT / ! 取反及引号短语
  const orBranches = splitOutsideQuotes(q, /\s+(?:OR|\|\|)\s+/i)
  const compiledBranches: Array<Array<{ negated: boolean; needle: string }>> = []

  for (const branch of orBranches) {
    const trimmed = branch.trim()
    if (!trimmed) continue
    const tokens = tokenizeAndBranch(trimmed)
    const terms: Array<{ negated: boolean; needle: string }> = []
    let nextNeg = false
    for (const tok of tokens) {
      const upper = tok.toUpperCase()
      if (upper === 'AND' || tok === '&&') continue
      if (upper === 'NOT' || tok === '!') {
        nextNeg = !nextNeg
        continue
      }
      let raw = tok
      let neg = nextNeg
      nextNeg = false
      if (!raw.startsWith('"') && raw.startsWith('!') && raw.length > 1) {
        neg = !neg
        raw = raw.slice(1)
      }
      if (raw.startsWith('"') && raw.endsWith('"') && raw.length >= 2) {
        raw = raw.slice(1, -1)
      }
      if (!raw) continue
      terms.push({ negated: neg, needle: caseSensitive ? raw : raw.toLowerCase() })
    }
    if (terms.length > 0) compiledBranches.push(terms)
  }

  if (compiledBranches.length === 0) return { ok: true, match: () => true }

  return {
    ok: true,
    match: (line: string) => {
      const hay = caseSensitive ? line : line.toLowerCase()
      return compiledBranches.some((terms) =>
        terms.every((t) => {
          const hit = hay.includes(t.needle)
          return t.negated ? !hit : hit
        })
      )
    }
  }
}

function splitOutsideQuotes(input: string, sep: RegExp): string[] {
  const parts: string[] = []
  let inQuote = false
  let cur = ''
  const tokens = input.split(/(")/)
  for (const seg of tokens) {
    if (seg === '"') {
      inQuote = !inQuote
      cur += seg
    } else if (inQuote) {
      cur += seg
    } else {
      const subs = seg.split(sep)
      if (subs.length === 1) {
        cur += subs[0]
      } else {
        parts.push(cur + subs[0])
        for (let i = 1; i < subs.length - 1; i += 1) parts.push(subs[i])
        cur = subs[subs.length - 1]
      }
    }
  }
  parts.push(cur)
  return parts
}

function tokenizeAndBranch(branch: string): string[] {
  const out: string[] = []
  const re = /!"[^"]*"|"[^"]*"|\S+/g
  let m: RegExpExecArray | null
  while ((m = re.exec(branch)) !== null) {
    out.push(m[0])
  }
  return out
}

/**
 * 提取日志行中的时间戳（返回毫秒数值，便于计算两行间耗时差 Δt）：
 * 1. ISO / 日期时间：2026-11-29 12:34:56.789 或 2026-11-29T12:34:56.789
 * 2. 时分秒毫秒：[12:34:56.789] 或 12:34:56.789（DevKit 串口/SSH 日志默认格式）
 * 3. Linux dmesg 相对秒：[   12.345678]
 */
export function extractTimestampMs(line: string): number | null {
  const iso = line.match(/(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,6}))?/)
  if (iso) {
    const [, y, mo, d, h, mi, s, frac = '0'] = iso
    const ms = Number(frac.slice(0, 3).padEnd(3, '0')) + Number(frac.slice(3, 6).padEnd(3, '0')) / 1000
    const base = Date.UTC(Number(y), Number(mo) - 1, Number(d), Number(h), Number(mi), Number(s))
    return base + ms
  }

  const hms = line.match(/(?:^|[\[\s])(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,6}))?(?:[\]\s]|$)/)
  if (hms) {
    const [, h, mi, s, frac = '0'] = hms
    const ms = Number(frac.slice(0, 3).padEnd(3, '0')) + Number(frac.slice(3, 6).padEnd(3, '0')) / 1000
    return ((Number(h) * 60 + Number(mi)) * 60 + Number(s)) * 1000 + ms
  }

  const dmesg = line.match(/\[\s*(\d+\.\d{1,6})\s*\]/)
  if (dmesg) {
    return Number(dmesg[1]) * 1000
  }

  return null
}

/** 格式化两个时间戳之间的耗时差 */
export function formatDurationMs(deltaMs: number): string {
  const sign = deltaMs < 0 ? '-' : '+'
  const abs = Math.abs(deltaMs)
  if (abs < 1) return `${sign}${Math.round(abs * 1000)} µs`
  if (abs < 1000) return `${sign}${Number(abs.toFixed(2))} ms`
  if (abs < 60_000) return `${sign}${(abs / 1000).toFixed(3)} s`
  const mins = Math.floor(abs / 60_000)
  const secs = ((abs % 60_000) / 1000).toFixed(2)
  return `${sign}${mins}m ${secs}s`
}

/** 为单行匹配第一条命中的高亮规则（用于行级配色） */
export function matchRowHighlight(line: string, rules: HighlightRule[]): HighlightRule | null {
  for (const r of rules) {
    if (!r.enabled || !r.pattern.trim()) continue
    try {
      if (r.isRegex) {
        if (new RegExp(r.pattern, 'i').test(line)) return r
      } else if (line.toLowerCase().includes(r.pattern.toLowerCase())) {
        return r
      }
    } catch {
      /* 忽略非法正则 */
    }
  }
  return null
}

/** 虚拟滚动安全高度上限（远低于 Chromium Blink ~33.5M px 与 float32 16.7M 精度上限） */
export const LOG_MAX_SCROLL_H = 15_000_000

export interface VirtualScrollMetrics {
  totalH: number
  spacerH: number
  isScaled: boolean
  maxVirtualTop: number
  maxScrollTop: number
}

/** 计算虚拟滚动几何参数（百万行以上自动启用平滑比例映射） */
export function computeVirtualMetrics(
  totalItems: number,
  rowHeight: number,
  viewportHeight: number,
  maxScrollH = LOG_MAX_SCROLL_H
): VirtualScrollMetrics {
  const safeItems = Math.max(0, totalItems)
  const safeVh = Math.max(0, viewportHeight)
  const totalH = safeItems * rowHeight
  const spacerH = Math.min(totalH, maxScrollH)
  const isScaled = totalH > maxScrollH
  const maxVirtualTop = Math.max(0, totalH - safeVh)
  const maxScrollTop = Math.max(0, spacerH - safeVh)
  return { totalH, spacerH, isScaled, maxVirtualTop, maxScrollTop }
}

export function scrollTopToVirtualTop(scrollTop: number, m: VirtualScrollMetrics): number {
  if (!m.isScaled || m.maxScrollTop <= 0) {
    return Math.max(0, Math.min(scrollTop, m.maxVirtualTop))
  }
  const clamped = Math.max(0, Math.min(scrollTop, m.maxScrollTop))
  return (clamped / m.maxScrollTop) * m.maxVirtualTop
}

export function virtualTopToScrollTop(virtualTop: number, m: VirtualScrollMetrics): number {
  if (!m.isScaled || m.maxVirtualTop <= 0) {
    return Math.max(0, Math.min(virtualTop, m.maxScrollTop))
  }
  const clamped = Math.max(0, Math.min(virtualTop, m.maxVirtualTop))
  return (clamped / m.maxVirtualTop) * m.maxScrollTop
}

/**
 * 计算虚拟窗口内实际已渲染首项的 translateY 偏移：
 * - 非缩放模式：严格锁定为 firstZeroIdx * rowHeight，与实时 scrollTop 解耦，彻底杜绝异步取数期间的回弹抖动
 * - 缩放模式：根据当前 scrollTop 与 virtualTop 的差值精确定位到对应视口像素
 */
export function computeWindowOffsetY(
  firstZeroIdx: number,
  rowHeight: number,
  scrollTop: number,
  virtualTop: number,
  isScaled: boolean
): number {
  const naturalY = firstZeroIdx * rowHeight
  if (!isScaled) return naturalY
  return scrollTop + (naturalY - virtualTop)
}

/** 判断闭区间缓存 [bufStart, bufEnd]（0-based）是否覆盖当前视口 [visStart, visEnd] 及预留边界 */
export function isBufferCovering(
  bufStart: number,
  bufEnd: number,
  visStart: number,
  visEnd: number,
  totalItems: number,
  margin: number
): boolean {
  if (totalItems <= 0 || bufEnd < bufStart) return false
  const needStart = Math.max(0, visStart - margin)
  const needEnd = Math.min(totalItems - 1, visEnd + margin)
  return bufStart <= needStart && bufEnd >= needEnd
}
