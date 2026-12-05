/**
 * 文本行对齐算法（Clean-Room 实现）：
 * - patience：Bram Cohen Patience Diff（唯一行 LIS 锚定 + 递归分治，代码/函数边界对齐优于 Myers）
 * - myers：标准 O(ND)（委托 jsdiff.diffArrays）
 * - unaligned：逐行硬对齐（不插入空洞，对标 Beyond Compare Unaligned 模式）
 * - 支持手动锚点（ManualAnchor / Align With）：按锚点切分两侧后分段对齐，强制锚点行配对
 */
import * as jsdiff from 'diff'
import type { ManualAnchor, TextAlignAlgo } from './diff'

export interface AlignChunk {
  kind: 'equal' | 'diff' | 'anchor'
  aStart: number
  aEnd: number
  bStart: number
  bEnd: number
}

/** Patience Sorting 求最长递增子序列（返回所选 pairs 的下标列表） */
function longestIncreasingPairs(pairs: Array<[number, number]>): Array<[number, number]> {
  const n = pairs.length
  if (n === 0) return []
  // tails[k] = 长度为 k+1 的递增子序列末尾元素在 pairs 中的下标
  const tails: number[] = []
  const prev = new Int32Array(n).fill(-1)

  for (let i = 0; i < n; i += 1) {
    const bIdx = pairs[i][1]
    let lo = 0
    let hi = tails.length
    while (lo < hi) {
      const mid = (lo + hi) >>> 1
      if (pairs[tails[mid]][1] < bIdx) lo = mid + 1
      else hi = mid
    }
    if (lo > 0) prev[i] = tails[lo - 1]
    tails[lo] = i
  }

  const out: Array<[number, number]> = []
  let k = tails[tails.length - 1]
  while (k >= 0) {
    out.push(pairs[k])
    k = prev[k]
  }
  out.reverse()
  return out
}

/** 找出在 a[aStart..aEnd) 与 b[bStart..bEnd) 中各自仅出现一次的匹配行对（按 a 下标有序） */
function uniqueCommonLines(
  aNorm: string[],
  aStart: number,
  aEnd: number,
  bNorm: string[],
  bStart: number,
  bEnd: number
): Array<[number, number]> {
  const aMap = new Map<string, number>() // -1 表示重复
  for (let i = aStart; i < aEnd; i += 1) {
    const k = aNorm[i]
    aMap.set(k, aMap.has(k) ? -1 : i)
  }
  const bMap = new Map<string, number>()
  for (let j = bStart; j < bEnd; j += 1) {
    const k = bNorm[j]
    if (!aMap.has(k) || aMap.get(k) === -1) continue
    bMap.set(k, bMap.has(k) ? -1 : j)
  }
  const pairs: Array<[number, number]> = []
  for (let i = aStart; i < aEnd; i += 1) {
    const k = aNorm[i]
    if (aMap.get(k) !== i) continue
    const bIdx = bMap.get(k)
    if (bIdx !== undefined && bIdx >= 0) {
      pairs.push([i, bIdx])
    }
  }
  return pairs
}

/** 使用 Myers (jsdiff.diffArrays) 对子区间对齐 */
function myersRange(
  aNorm: string[],
  aStart: number,
  aEnd: number,
  bNorm: string[],
  bStart: number,
  bEnd: number,
  out: AlignChunk[]
): void {
  if (aStart === aEnd && bStart === bEnd) return
  if (aStart === aEnd || bStart === bEnd) {
    out.push({ kind: 'diff', aStart, aEnd, bStart, bEnd })
    return
  }
  const aSlice = aNorm.slice(aStart, aEnd)
  const bSlice = bNorm.slice(bStart, bEnd)
  const parts = jsdiff.diffArrays(aSlice, bSlice)
  let ai = aStart
  let bi = bStart
  let idx = 0
  while (idx < parts.length) {
    const p = parts[idx]
    if (p.added || p.removed) {
      const ds = ai
      const bs = bi
      while (idx < parts.length && (parts[idx].added || parts[idx].removed)) {
        if (parts[idx].removed) ai += parts[idx].value.length
        else bi += parts[idx].value.length
        idx += 1
      }
      out.push({ kind: 'diff', aStart: ds, aEnd: ai, bStart: bs, bEnd: bi })
    } else {
      const len = p.value.length
      out.push({ kind: 'equal', aStart: ai, aEnd: ai + len, bStart: bi, bEnd: bi + len })
      ai += len
      bi += len
      idx += 1
    }
  }
}

/** 递归 Patience Diff */
function patienceRange(
  aNorm: string[],
  aStart: number,
  aEnd: number,
  bNorm: string[],
  bStart: number,
  bEnd: number,
  out: AlignChunk[]
): void {
  // 1. 剥离公共前缀
  let p = 0
  const maxPre = Math.min(aEnd - aStart, bEnd - bStart)
  while (p < maxPre && aNorm[aStart + p] === bNorm[bStart + p]) p += 1
  if (p > 0) {
    out.push({ kind: 'equal', aStart, aEnd: aStart + p, bStart, bEnd: bStart + p })
    aStart += p
    bStart += p
  }

  // 2. 剥离公共后缀
  let s = 0
  const maxSuf = Math.min(aEnd - aStart, bEnd - bStart)
  while (s < maxSuf && aNorm[aEnd - 1 - s] === bNorm[bEnd - 1 - s]) s += 1
  const sufA = aEnd - s
  const sufB = bEnd - s

  // 3. 中间区段：找唯一匹配行 + LIS
  if (aStart < sufA || bStart < sufB) {
    if (aStart === sufA || bStart === sufB) {
      out.push({ kind: 'diff', aStart, aEnd: sufA, bStart, bEnd: sufB })
    } else {
      const uniques = uniqueCommonLines(aNorm, aStart, sufA, bNorm, bStart, sufB)
      const anchors = longestIncreasingPairs(uniques)
      if (anchors.length === 0) {
        // 无唯一公共行时回退 Myers
        myersRange(aNorm, aStart, sufA, bNorm, bStart, sufB, out)
      } else {
        let curA = aStart
        let curB = bStart
        for (const [mA, mB] of anchors) {
          if (curA < mA || curB < mB) {
            patienceRange(aNorm, curA, mA, bNorm, curB, mB, out)
          }
          out.push({ kind: 'equal', aStart: mA, aEnd: mA + 1, bStart: mB, bEnd: mB + 1 })
          curA = mA + 1
          curB = mB + 1
        }
        if (curA < sufA || curB < sufB) {
          patienceRange(aNorm, curA, sufA, bNorm, curB, sufB, out)
        }
      }
    }
  }

  if (s > 0) {
    out.push({ kind: 'equal', aStart: sufA, aEnd, bStart: sufB, bEnd })
  }
}

/** 逐行硬对齐（Unaligned） */
function unalignedRange(
  aNorm: string[],
  aStart: number,
  aEnd: number,
  bNorm: string[],
  bStart: number,
  bEnd: number,
  out: AlignChunk[]
): void {
  const aLen = aEnd - aStart
  const bLen = bEnd - bStart
  const common = Math.min(aLen, bLen)
  let i = 0
  while (i < common) {
    const eq = aNorm[aStart + i] === bNorm[bStart + i]
    const start = i
    while (i < common && (aNorm[aStart + i] === bNorm[bStart + i]) === eq) i += 1
    out.push({
      kind: eq ? 'equal' : 'diff',
      aStart: aStart + start,
      aEnd: aStart + i,
      bStart: bStart + start,
      bEnd: bStart + i
    })
  }
  if (aLen > common || bLen > common) {
    out.push({
      kind: 'diff',
      aStart: aStart + common,
      aEnd,
      bStart: bStart + common,
      bEnd
    })
  }
}

/** 合并相邻同类型 chunk，避免切碎相邻 equal/diff 块 */
function coalesceChunks(chunks: AlignChunk[]): AlignChunk[] {
  const merged: AlignChunk[] = []
  for (const c of chunks) {
    const last = merged[merged.length - 1]
    if (
      last &&
      last.kind === c.kind &&
      c.kind !== 'anchor' &&
      last.aEnd === c.aStart &&
      last.bEnd === c.bStart
    ) {
      last.aEnd = c.aEnd
      last.bEnd = c.bEnd
    } else {
      merged.push({ ...c })
    }
  }
  return merged
}

/**
 * 归一化并过滤有效手动锚点：
 * - 转 0-based 坐标，过滤越界
 * - 按 left 升序排列，要求 right 严格递增（丢弃交叉锚点）
 */
function sanitizeAnchors(anchors: ManualAnchor[] | undefined, aLen: number, bLen: number): Array<[number, number]> {
  if (!anchors || anchors.length === 0) return []
  const valid = anchors
    .map((x): [number, number] => [x.leftLine - 1, x.rightLine - 1])
    .filter(([l, r]) => l >= 0 && l < aLen && r >= 0 && r < bLen)
    .sort((x, y) => (x[0] !== y[0] ? x[0] - y[0] : x[1] - y[1]))
  const out: Array<[number, number]> = []
  for (const pair of valid) {
    const prev = out[out.length - 1]
    if (!prev || (pair[0] > prev[0] && pair[1] > prev[1])) {
      out.push(pair)
    }
  }
  return out
}

/** 统一对齐入口 */
export function alignLines(
  aNorm: string[],
  bNorm: string[],
  algo: TextAlignAlgo = 'patience',
  anchors?: ManualAnchor[]
): AlignChunk[] {
  const raw: AlignChunk[] = []
  const runRange =
    algo === 'myers' ? myersRange : algo === 'unaligned' ? unalignedRange : patienceRange

  const safeAnchors = sanitizeAnchors(anchors, aNorm.length, bNorm.length)
  if (safeAnchors.length === 0) {
    runRange(aNorm, 0, aNorm.length, bNorm, 0, bNorm.length, raw)
    return coalesceChunks(raw)
  }

  let curA = 0
  let curB = 0
  for (const [mA, mB] of safeAnchors) {
    if (curA < mA || curB < mB) {
      runRange(aNorm, curA, mA, bNorm, curB, mB, raw)
    }
    raw.push({
      kind: aNorm[mA] === bNorm[mB] ? 'equal' : 'anchor',
      aStart: mA,
      aEnd: mA + 1,
      bStart: mB,
      bEnd: mB + 1
    })
    curA = mA + 1
    curB = mB + 1
  }
  if (curA < aNorm.length || curB < bNorm.length) {
    runRange(aNorm, curA, aNorm.length, bNorm, curB, bNorm.length, raw)
  }
  return coalesceChunks(raw)
}
