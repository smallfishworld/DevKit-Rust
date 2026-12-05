/**
 * SFTP 双栏文件管理器共享类型与纯函数（主进程、渲染端与单测共用）
 * - POSIX 路径拼接与父目录推导（远端 Linux/RTOS 统一正斜杠）
 * - Unix 权限位格式化（0755 -> rwxr-xr-x）与八进制字符串校验
 * - 文件条目排序（目录始终置顶）与体积格式化
 */
import type { SshParams } from './ssh'

export interface SftpEntry {
  name: string
  path: string
  isDir: boolean
  isSymlink: boolean
  size: number
  mtimeMs: number
  /** Unix mode（本地 Windows 环境下可为 0） */
  mode: number
  /** 如 rwxr-xr-x */
  permissions: string
}

export type SftpSortKey = 'name' | 'size' | 'mtime'

export type SftpTransferStatus = 'pending' | 'running' | 'done' | 'error'

export interface SftpTransferItem {
  id: string
  direction: 'upload' | 'download'
  name: string
  localPath: string
  remotePath: string
  totalBytes: number
  transferredBytes: number
  status: SftpTransferStatus
  error?: string
}

export interface SftpConnectReq {
  params: SshParams
}

export interface SftpConnectRes {
  ok: boolean
  homeDir?: string
  error?: string
}

export interface SftpListRes {
  ok: boolean
  dir: string
  entries: SftpEntry[]
  error?: string
}

/** 远端 POSIX 路径拼接 */
export function posixJoin(base: string, name: string): string {
  const cleanName = name.replace(/^\/+/, '')
  if (!base || base === '/') return `/${cleanName}`
  const trimmed = base.replace(/\/+$/, '')
  return cleanName ? `${trimmed}/${cleanName}` : trimmed || '/'
}

/** 远端 POSIX 上级目录 */
export function posixDirname(p: string): string {
  if (!p || p === '/') return '/'
  const trimmed = p.replace(/\/+$/, '')
  const idx = trimmed.lastIndexOf('/')
  if (idx <= 0) return '/'
  return trimmed.slice(0, idx)
}

/** Unix mode 数值 → rwxr-xr-x */
export function formatPermissions(mode: number): string {
  if (!mode) return '---------'
  const bits = mode & 0o777
  const tri = (shift: number): string =>
    `${bits & (4 << shift) ? 'r' : '-'}${bits & (2 << shift) ? 'w' : '-'}${bits & (1 << shift) ? 'x' : '-'}`
  return `${tri(6)}${tri(3)}${tri(0)}`
}

/** 校验并解析八进制权限字符串（如 "755" / "0644"），非法返回 null */
export function parseOctalMode(input: string): number | null {
  const clean = input.trim().replace(/^0o/i, '')
  if (!/^[0-7]{3,4}$/.test(clean)) return null
  return parseInt(clean, 8)
}

/** 排序：目录始终置顶，其后按指定字段排序 */
export function sortSftpEntries(entries: SftpEntry[], key: SftpSortKey, asc = true): SftpEntry[] {
  const dirFactor = asc ? 1 : -1
  return [...entries].sort((a, b) => {
    if (a.isDir !== b.isDir) return a.isDir ? -1 : 1
    if (key === 'size') return (a.size - b.size) * dirFactor || a.name.localeCompare(b.name)
    if (key === 'mtime') return (a.mtimeMs - b.mtimeMs) * dirFactor || a.name.localeCompare(b.name)
    return a.name.localeCompare(b.name) * dirFactor
  })
}

export function formatFileSize(bytes: number): string {
  if (bytes < 0) return '—'
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`
}
