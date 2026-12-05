/**
 * 文件夹对比过滤与同步计划纯函数模块（对标 Beyond Compare Favorites + Sync Presets）
 * 渲染端与单测共用，无 IPC / DOM 依赖
 */
import type { FolderEntry, FolderFavFilter, SyncPlanItem, SyncPreset } from './diff'

/** 判断文件条目是否匹配快捷过滤组（Favorites） */
export function matchesFavFilter(entry: FolderEntry, fav: FolderFavFilter): boolean {
  if (fav === 'all') return true
  if (entry.isDir) return true
  const st = entry.status
  if (fav === 'diffs') return st === 'differ' || st === 'only-left' || st === 'only-right'
  if (fav === 'same') return st === 'identical'
  if (fav === 'no-orphans') return st === 'differ' || st === 'identical'
  if (fav === 'left-newer') {
    if (st === 'only-left') return true
    if (st === 'differ' && entry.left && entry.right) return entry.left.mtimeMs > entry.right.mtimeMs
    return false
  }
  if (fav === 'right-newer') {
    if (st === 'only-right') return true
    if (st === 'differ' && entry.left && entry.right) return entry.right.mtimeMs > entry.left.mtimeMs
    return false
  }
  return true
}

/**
 * 根据同步预设生成干跑预览计划（Dry-Run Sync Plan）：
 * - update-right：将仅左与左侧较新的差异文件复制到右侧
 * - update-left：将仅右与右侧较新的差异文件复制到左侧
 * - mirror-right：右侧镜像为左侧（复制所有仅左与差异，删除所有仅右）
 * - mirror-left：左侧镜像为右侧（复制所有仅右与差异，删除所有仅左）
 */
export function buildSyncPlan(entries: FolderEntry[], preset: SyncPreset): SyncPlanItem[] {
  const plan: SyncPlanItem[] = []
  for (const e of entries) {
    if (e.isDir || e.status === 'identical' || e.status === 'ignored') continue
    if (preset === 'update-right') {
      if (e.status === 'only-left') {
        plan.push({ rel: e.rel, dir: 'left-to-right', op: 'copy', reason: 'orphan' })
      } else if (e.status === 'differ' && e.left && e.right && e.left.mtimeMs > e.right.mtimeMs) {
        plan.push({ rel: e.rel, dir: 'left-to-right', op: 'copy', reason: 'newer' })
      }
    } else if (preset === 'update-left') {
      if (e.status === 'only-right') {
        plan.push({ rel: e.rel, dir: 'right-to-left', op: 'copy', reason: 'orphan' })
      } else if (e.status === 'differ' && e.left && e.right && e.right.mtimeMs > e.left.mtimeMs) {
        plan.push({ rel: e.rel, dir: 'right-to-left', op: 'copy', reason: 'newer' })
      }
    } else if (preset === 'mirror-right') {
      if (e.status === 'only-left') {
        plan.push({ rel: e.rel, dir: 'left-to-right', op: 'copy', reason: 'orphan' })
      } else if (e.status === 'differ') {
        plan.push({ rel: e.rel, dir: 'left-to-right', op: 'copy', reason: 'differ' })
      } else if (e.status === 'only-right') {
        plan.push({ rel: e.rel, dir: 'left-to-right', op: 'delete', reason: 'orphan' })
      }
    } else if (preset === 'mirror-left') {
      if (e.status === 'only-right') {
        plan.push({ rel: e.rel, dir: 'right-to-left', op: 'copy', reason: 'orphan' })
      } else if (e.status === 'differ') {
        plan.push({ rel: e.rel, dir: 'right-to-left', op: 'copy', reason: 'differ' })
      } else if (e.status === 'only-left') {
        plan.push({ rel: e.rel, dir: 'right-to-left', op: 'delete', reason: 'orphan' })
      }
    }
  }
  return plan
}
