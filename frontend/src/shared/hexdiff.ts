/**
 * 十六进制对比与嵌入式 Data Inspector 纯函数模块（主进程、渲染端与单测共用）
 * - align='none'（默认）：固定 16 字节 1:1 硬偏移对比
 * - align='fast'：字节级动态对齐（对标 Beyond Compare Hex Compare，解决固件增删字节导致的后续全红错位）
 * - inspectBytes()：嵌入式 Data Inspector（支持大小端、Int8/16/32、UInt8/16/32、Float32、Binary、ASCII）
 */
import * as jsdiff from 'diff'
import type { HexDiffReq, HexDiffRes, HexRow, HexRowType } from './diff'

const ROW = 16
/** 字节级精确对齐上限（超出则降级为 16 字节块对齐，避免超大固件 O(ND) 卡顿） */
const BYTE_ALIGN_LIMIT = 32768

export function hexDiff(req: HexDiffReq): HexDiffRes {
  const left = hexToBytes(req.leftHex)
  const right = hexToBytes(req.rightHex)
  if (req.align === 'fast') {
    return hexDiffAligned(left, right)
  }
  return hexDiffFixed(left, right)
}

/** 固定 16 字节 1:1 硬偏移对比 */
function hexDiffFixed(left: number[], right: number[]): HexDiffRes {
  const rows: HexRow[] = []
  const n = Math.max(left.length, right.length)
  let diffCount = 0

  for (let off = 0; off < n; off += ROW) {
    const lBytes: number[] = []
    const rBytes: number[] = []
    for (let i = 0; i < ROW; i += 1) {
      const pos = off + i
      const lb = pos < left.length ? left[pos] : -1
      const rb = pos < right.length ? right[pos] : -1
      lBytes.push(lb)
      rBytes.push(rb)
      if (lb !== rb) diffCount += 1
    }
    rows.push({
      offset: off,
      leftOffset: off,
      rightOffset: off,
      left: fmtRow(lBytes),
      right: fmtRow(rBytes),
      leftBytes: lBytes,
      rightBytes: rBytes,
      type: classify(lBytes, rBytes)
    })
  }

  return { rows, leftSize: left.length, rightSize: right.length, diffCount, identical: diffCount === 0 }
}

/** 字节级动态对齐对比（插入/删除处补 -1 缺位，后续相同字节重新对齐） */
function hexDiffAligned(left: number[], right: number[]): HexDiffRes {
  const alignedL: number[] = []
  const alignedR: number[] = []

  if (left.length + right.length <= BYTE_ALIGN_LIMIT) {
    const parts = jsdiff.diffArrays(left, right)
    let i = 0
    while (i < parts.length) {
      const p = parts[i]
      if (p.added || p.removed) {
        const dels: number[] = []
        const adds: number[] = []
        while (i < parts.length && (parts[i].added || parts[i].removed)) {
          if (parts[i].removed) dels.push(...parts[i].value)
          else adds.push(...parts[i].value)
          i += 1
        }
        const maxLen = Math.max(dels.length, adds.length)
        for (let k = 0; k < maxLen; k += 1) {
          alignedL.push(k < dels.length ? dels[k] : -1)
          alignedR.push(k < adds.length ? adds[k] : -1)
        }
      } else {
        for (const b of p.value) {
          alignedL.push(b)
          alignedR.push(b)
        }
        i += 1
      }
    }
  } else {
    // 大文件降级为 16 字节块级对齐
    const lChunks = chunkHexStrings(left)
    const rChunks = chunkHexStrings(right)
    const parts = jsdiff.diffArrays(lChunks, rChunks)
    let li = 0
    let ri = 0
    for (const p of parts) {
      if (p.removed) {
        for (let c = 0; c < p.value.length; c += 1) {
          const base = (li + c) * ROW
          for (let k = 0; k < ROW; k += 1) {
            if (base + k < left.length) {
              alignedL.push(left[base + k])
              alignedR.push(-1)
            }
          }
        }
        li += p.value.length
      } else if (p.added) {
        for (let c = 0; c < p.value.length; c += 1) {
          const base = (ri + c) * ROW
          for (let k = 0; k < ROW; k += 1) {
            if (base + k < right.length) {
              alignedL.push(-1)
              alignedR.push(right[base + k])
            }
          }
        }
        ri += p.value.length
      } else {
        for (let c = 0; c < p.value.length; c += 1) {
          const lBase = (li + c) * ROW
          const rBase = (ri + c) * ROW
          for (let k = 0; k < ROW; k += 1) {
            const lb = lBase + k < left.length ? left[lBase + k] : -1
            const rb = rBase + k < right.length ? right[rBase + k] : -1
            if (lb >= 0 || rb >= 0) {
              alignedL.push(lb)
              alignedR.push(rb)
            }
          }
        }
        li += p.value.length
        ri += p.value.length
      }
    }
  }

  const rows: HexRow[] = []
  let diffCount = 0
  let curLOff = 0
  let curROff = 0
  for (let off = 0; off < alignedL.length; off += ROW) {
    const rowLOff = curLOff
    const rowROff = curROff
    const lBytes: number[] = []
    const rBytes: number[] = []
    for (let k = 0; k < ROW; k += 1) {
      const idx = off + k
      const lb = idx < alignedL.length ? alignedL[idx] : -1
      const rb = idx < alignedR.length ? alignedR[idx] : -1
      lBytes.push(lb)
      rBytes.push(rb)
      if (lb >= 0) curLOff += 1
      if (rb >= 0) curROff += 1
      if (lb !== rb) diffCount += 1
    }
    rows.push({
      offset: off,
      leftOffset: rowLOff,
      rightOffset: rowROff,
      left: fmtRow(lBytes),
      right: fmtRow(rBytes),
      leftBytes: lBytes,
      rightBytes: rBytes,
      type: classify(lBytes, rBytes)
    })
  }
  return { rows, leftSize: left.length, rightSize: right.length, diffCount, identical: diffCount === 0 }
}

function chunkHexStrings(bytes: number[]): string[] {
  const out: string[] = []
  for (let i = 0; i < bytes.length; i += ROW) {
    out.push(bytes.slice(i, i + ROW).join(','))
  }
  return out
}

/** 字节数组 → 16 个两位 hex 或 '--' */
function fmtRow(bytes: number[]): string {
  return bytes.map((b) => (b < 0 ? '--' : b.toString(16).padStart(2, '0').toUpperCase())).join(' ')
}

/** 单行类型 */
function classify(l: number[], r: number[]): HexRowType {
  const same = l.every((b, i) => b === r[i])
  if (same) return 'same'
  if (r.every((b) => b < 0)) return 'left'
  if (l.every((b) => b < 0)) return 'right'
  const lLen = l.filter((b) => b >= 0).length
  const rLen = r.filter((b) => b >= 0).length
  if (lLen > rLen) return 'left'
  if (rLen > lLen) return 'right'
  return 'lt'
}

/** "AA BB" 空格分隔大写 hex 串 → 字节数组 */
export function hexToBytes(hex: string): number[] {
  if (!hex) return []
  return hex
    .trim()
    .split(/\s+/)
    .filter((s) => s && s !== '--')
    .map((s) => parseInt(s, 16) & 0xff)
}

/** 字节数组 → "AA BB" 空格分隔大写 hex 串 */
export function bytesToHex(bytes: number[]): string {
  return bytes
    .filter((b) => b >= 0 && b <= 255)
    .map((b) => b.toString(16).padStart(2, '0').toUpperCase())
    .join(' ')
}

/** 嵌入式 Data Inspector 解码结果 */
export interface ByteInspection {
  offset: number
  hex: string
  bin: string
  ascii: string
  u8: number
  i8: number
  u16: number | null
  i16: number | null
  u32: number | null
  i32: number | null
  f32: string | null
}

/** 从原始字节数组指定偏移解码常见嵌入式数据类型 */
export function inspectBytes(
  bytes: number[],
  offset: number,
  littleEndian = true
): ByteInspection | null {
  if (offset < 0 || offset >= bytes.length) return null
  const b0 = bytes[offset] & 0xff
  const avail = bytes.length - offset
  const buf = new ArrayBuffer(4)
  const view = new DataView(buf)
  for (let i = 0; i < Math.min(4, avail); i += 1) {
    view.setUint8(i, bytes[offset + i] & 0xff)
  }
  const f32Val = avail >= 4 ? view.getFloat32(0, littleEndian) : null
  return {
    offset,
    hex: `0x${b0.toString(16).padStart(2, '0').toUpperCase()}`,
    bin: b0.toString(2).padStart(8, '0'),
    ascii: b0 >= 32 && b0 <= 126 ? String.fromCharCode(b0) : '·',
    u8: b0,
    i8: view.getInt8(0),
    u16: avail >= 2 ? view.getUint16(0, littleEndian) : null,
    i16: avail >= 2 ? view.getInt16(0, littleEndian) : null,
    u32: avail >= 4 ? view.getUint32(0, littleEndian) : null,
    i32: avail >= 4 ? view.getInt32(0, littleEndian) : null,
    f32: f32Val !== null ? (Number.isFinite(f32Val) ? Number(f32Val.toPrecision(6)).toString() : String(f32Val)) : null
  }
}
