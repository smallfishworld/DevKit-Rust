/**
 * 三向文本合并引擎（Clean-Room 3-Way Merge，对标 Beyond Compare Text Merge）：
 * - 输入：base（共同祖先 / Center）、left（左侧）、right（右侧）
 * - 原理：分别计算 base->left 与 base->right 的行级对齐映射，按 base 坐标切片合并为有序区间：
 *   - same：两侧均未改动
 *   - left：仅左侧改动 → 自动采纳左侧
 *   - right：仅右侧改动 → 自动采纳右侧
 *   - both-same：两侧做了完全相同的改动 → 自动采纳
 *   - conflict：两侧做了不同改动 → 标记冲突，支持 Take Left / Right / Base / Both 决策
 */
import type { DiffOpts } from './diff'
import { alignLines } from './patience'
import { normalizeLine, splitLines } from './textdiff'

export type MergeRegionKind = 'same' | 'left' | 'right' | 'both-same' | 'conflict'
export type MergeChoice = 'auto' | 'left' | 'right' | 'base' | 'both-lr' | 'both-rl'

export interface MergeRegion {
  id: number
  kind: MergeRegionKind
  baseLines: string[]
  leftLines: string[]
  rightLines: string[]
  /** 当前选择的输出行 */
  choice: MergeChoice
}

export interface Merge3Result {
  regions: MergeRegion[]
  conflictCount: number
  autoResolvedCount: number
  sameCount: number
}

interface EditSpan {
  baseStart: number
  baseEnd: number
  sideLines: string[]
}

/** 提取 base -> side 的变更区间列表（以 base 0-based 行坐标定位） */
function extractEdits(baseLines: string[], sideLines: string[], opts: DiffOpts): EditSpan[] {
  const bNorm = baseLines.map((l) => normalizeLine(l, opts))
  const sNorm = sideLines.map((l) => normalizeLine(l, opts))
  const chunks = alignLines(bNorm, sNorm, opts.algo ?? 'patience')
  const edits: EditSpan[] = []
  for (const ch of chunks) {
    if (ch.kind === 'equal') continue
    edits.push({
      baseStart: ch.aStart,
      baseEnd: ch.aEnd,
      sideLines: sideLines.slice(ch.bStart, ch.bEnd)
    })
  }
  return edits
}

/** 将某侧在 [start..end) 范围内的编辑映射到对应输出行 */
function materializeSide(
  baseLines: string[],
  edits: EditSpan[],
  start: number,
  end: number
): string[] {
  const out: string[] = []
  let pos = start
  for (const e of edits) {
    if (e.baseEnd < start) continue
    if (e.baseStart > end) break
    if (e.baseStart > pos) out.push(...baseLines.slice(pos, e.baseStart))
    out.push(...e.sideLines)
    pos = Math.max(pos, e.baseEnd)
  }
  if (pos < end) out.push(...baseLines.slice(pos, end))
  return out
}

function linesEqual(a: string[], b: string[], opts: DiffOpts): boolean {
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i += 1) {
    if (normalizeLine(a[i], opts) !== normalizeLine(b[i], opts)) return false
  }
  return true
}

/** 执行三向合并 */
export function merge3(baseText: string, leftText: string, rightText: string, opts: DiffOpts): Merge3Result {
  const baseLines = splitLines(baseText)
  const leftLines = splitLines(leftText)
  const rightLines = splitLines(rightText)

  const lEdits = extractEdits(baseLines, leftLines, opts)
  const rEdits = extractEdits(baseLines, rightLines, opts)

  // 合并重叠的 base 变更区间
  type TaggedSpan = { baseStart: number; baseEnd: number; side: 'l' | 'r'; edit: EditSpan }
  const all: TaggedSpan[] = [
    ...lEdits.map((edit): TaggedSpan => ({ baseStart: edit.baseStart, baseEnd: edit.baseEnd, side: 'l', edit })),
    ...rEdits.map((edit): TaggedSpan => ({ baseStart: edit.baseStart, baseEnd: edit.baseEnd, side: 'r', edit }))
  ].sort((a, b) => (a.baseStart !== b.baseStart ? a.baseStart - b.baseStart : a.baseEnd - b.baseEnd))

  const groups: Array<{ start: number; end: number; l: EditSpan[]; r: EditSpan[] }> = []
  for (const sp of all) {
    const last = groups[groups.length - 1]
    const overlaps =
      last &&
      (sp.baseStart < last.end ||
        (sp.baseStart === last.end && (sp.baseStart === sp.baseEnd || last.start === last.end)))
    if (overlaps) {
      last.end = Math.max(last.end, sp.baseEnd)
      if (sp.side === 'l') last.l.push(sp.edit)
      else last.r.push(sp.edit)
    } else {
      groups.push({
        start: sp.baseStart,
        end: sp.baseEnd,
        l: sp.side === 'l' ? [sp.edit] : [],
        r: sp.side === 'r' ? [sp.edit] : []
      })
    }
  }

  const regions: MergeRegion[] = []
  let curBase = 0
  let conflictCount = 0
  let autoResolvedCount = 0
  let sameCount = 0

  for (const g of groups) {
    if (g.start > curBase) {
      const seg = baseLines.slice(curBase, g.start)
      regions.push({
        id: regions.length,
        kind: 'same',
        baseLines: seg,
        leftLines: seg,
        rightLines: seg,
        choice: 'auto'
      })
      sameCount += seg.length
    }

    const baseSeg = baseLines.slice(g.start, g.end)
    const leftSeg = materializeSide(baseLines, g.l, g.start, g.end)
    const rightSeg = materializeSide(baseLines, g.r, g.start, g.end)

    let kind: MergeRegionKind
    if (g.l.length > 0 && g.r.length === 0) {
      kind = 'left'
      autoResolvedCount += 1
    } else if (g.r.length > 0 && g.l.length === 0) {
      kind = 'right'
      autoResolvedCount += 1
    } else if (linesEqual(leftSeg, rightSeg, opts)) {
      kind = 'both-same'
      autoResolvedCount += 1
    } else {
      kind = 'conflict'
      conflictCount += 1
    }

    regions.push({
      id: regions.length,
      kind,
      baseLines: baseSeg,
      leftLines: leftSeg,
      rightLines: rightSeg,
      choice: 'auto'
    })
    curBase = g.end
  }

  if (curBase < baseLines.length) {
    const seg = baseLines.slice(curBase)
    regions.push({
      id: regions.length,
      kind: 'same',
      baseLines: seg,
      leftLines: seg,
      rightLines: seg,
      choice: 'auto'
    })
    sameCount += seg.length
  }

  return { regions, conflictCount, autoResolvedCount, sameCount }
}

/** 按当前各区块决策生成合并输出文本 */
export function buildMergedText(regions: MergeRegion[], eol = '\n'): string {
  const out: string[] = []
  for (const r of regions) {
    if (r.choice === 'left') {
      out.push(...r.leftLines)
    } else if (r.choice === 'right') {
      out.push(...r.rightLines)
    } else if (r.choice === 'base') {
      out.push(...r.baseLines)
    } else if (r.choice === 'both-lr') {
      out.push(...r.leftLines, ...r.rightLines)
    } else if (r.choice === 'both-rl') {
      out.push(...r.rightLines, ...r.leftLines)
    } else {
      // auto
      if (r.kind === 'same') out.push(...r.baseLines)
      else if (r.kind === 'left' || r.kind === 'both-same') out.push(...r.leftLines)
      else if (r.kind === 'right') out.push(...r.rightLines)
      else {
        out.push('<<<<<<< LEFT', ...r.leftLines, '=======', ...r.rightLines, '>>>>>>> RIGHT')
      }
    }
  }
  return out.join(eol)
}
