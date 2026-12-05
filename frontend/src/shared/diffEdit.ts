/**
 * 文本对比编辑与撤销重做纯函数模块（渲染层与单测共用）
 * - 行级就地编辑（保留原行尾风格 CRLF / LF）
 * - 单行 / 整块复制到对侧
 * - 有界 Undo / Redo 历史栈
 */
import type { AlignRow } from './diff'

export interface TextPairSnapshot {
  left: string
  right: string
}

/** 按指定行尾拆行 */
export function splitByEol(text: string, eol: string): string[] {
  return text.split(eol === '\r\n' ? /\r\n/ : /\n/)
}

/** 有效行数（去掉末尾换行产生的尾空串，与 diff 引擎 1-based 行号对齐） */
export function effectiveLineCount(lines: string[]): number {
  return lines.length > 0 && lines[lines.length - 1] === '' ? lines.length - 1 : lines.length
}

/** 替换指定 1-based 行内容（保留其余行与原行尾） */
export function replaceLineText(text: string, eol: string, lineNo: number, nextLine: string): string {
  if (lineNo < 1) return text
  const lines = splitByEol(text, eol)
  const idx = lineNo - 1
  if (idx >= lines.length) {
    while (lines.length < idx) lines.push('')
    lines.push(nextLine)
  } else {
    lines[idx] = nextLine
  }
  return lines.join(eol)
}

/** 取对齐行一侧的纯文本 */
export function rowSideText(row: AlignRow, side: 'left' | 'right'): string {
  const cell = side === 'left' ? row.left : row.right
  if (!cell) return ''
  return cell.segs.map((s) => s.text).join('')
}

/** 计算单侧独有行插入到对侧的目标数组下标 */
export function findInsertIndex(
  rows: AlignRow[],
  fromRowIdx: number,
  targetSide: 'left' | 'right',
  arrLen: number
): number {
  for (let i = fromRowIdx + 1; i < rows.length; i += 1) {
    const cell = targetSide === 'left' ? rows[i].left : rows[i].right
    if (cell) return cell.no - 1
  }
  return arrLen
}

/** 单行复制到对侧 */
export function applyRowCopy(
  left: string,
  right: string,
  leftEol: string,
  rightEol: string,
  rows: AlignRow[],
  rowIdx: number,
  dir: 'l' | 'r'
): TextPairSnapshot {
  const row = rows[rowIdx]
  if (!row) return { left, right }
  const L = splitByEol(left, leftEol)
  const R = splitByEol(right, rightEol)
  if (dir === 'r') {
    if (!row.left) return { left, right }
    const text = rowSideText(row, 'left')
    if (row.right) R[row.right.no - 1] = text
    else R.splice(findInsertIndex(rows, rowIdx, 'right', effectiveLineCount(R)), 0, text)
    return { left, right: R.join(rightEol) }
  }
  if (!row.right) return { left, right }
  const text = rowSideText(row, 'right')
  if (row.left) L[row.left.no - 1] = text
  else L.splice(findInsertIndex(rows, rowIdx, 'left', effectiveLineCount(L)), 0, text)
  return { left: L.join(leftEol), right }
}

/** 整块复制到对侧 */
export function applyBlockCopy(
  left: string,
  right: string,
  leftEol: string,
  rightEol: string,
  rows: AlignRow[],
  block: number,
  dir: 'l' | 'r',
  canCopy: (row: AlignRow, dir: 'l' | 'r') => boolean
): TextPairSnapshot {
  const L = splitByEol(left, leftEol)
  const R = splitByEol(right, rightEol)
  const inserts: Array<{ at: number; text: string }> = []
  rows.forEach((row, i) => {
    if (row.block !== block || !canCopy(row, dir)) return
    if (dir === 'r') {
      const text = rowSideText(row, 'left')
      if (row.right) R[row.right.no - 1] = text
      else inserts.push({ at: findInsertIndex(rows, i, 'right', effectiveLineCount(R)), text })
    } else {
      const text = rowSideText(row, 'right')
      if (row.left) L[row.left.no - 1] = text
      else inserts.push({ at: findInsertIndex(rows, i, 'left', effectiveLineCount(L)), text })
    }
  })
  inserts.sort((a, b) => b.at - a.at)
  const target = dir === 'r' ? R : L
  for (const ins of inserts) target.splice(ins.at, 0, ins.text)
  return dir === 'r' ? { left, right: R.join(rightEol) } : { left: L.join(leftEol), right }
}

/** 有界 Undo / Redo 历史栈 */
export class UndoHistory<T> {
  private past: T[] = []
  private future: T[] = []
  private readonly limit: number

  constructor(limit = 50) {
    this.limit = limit
  }

  get canUndo(): boolean {
    return this.past.length > 0
  }

  get canRedo(): boolean {
    return this.future.length > 0
  }

  push(snapshot: T): void {
    this.past.push(snapshot)
    if (this.past.length > this.limit) this.past.shift()
    this.future = []
  }

  undo(current: T): T | null {
    const prev = this.past.pop()
    if (prev === undefined) return null
    this.future.push(current)
    return prev
  }

  redo(current: T): T | null {
    const next = this.future.pop()
    if (next === undefined) return null
    this.past.push(current)
    return next
  }

  clear(): void {
    this.past = []
    this.future = []
  }
}
