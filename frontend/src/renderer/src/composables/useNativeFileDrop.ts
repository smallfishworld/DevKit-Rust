import { onBeforeUnmount, onMounted, type Ref } from 'vue'
import type { NativeFileDropEvent } from '../../../platform/tauri-bridge'

export function isPointInsideVisibleElement(el: HTMLElement | null, x: number, y: number): boolean {
  if (!el || !el.isConnected) return false
  const rect = el.getBoundingClientRect()
  if (rect.width <= 0 || rect.height <= 0) return false
  return x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom
}

/**
 * 订阅 Tauri v2 原生系统文件拖放事件（解决 WebView2/WKWebView 开启原生拖放后 DOM @drop 不触发的问题）。
 * 仅当目标元素当前可见且落点位于其边界矩形内时触发，不会误触后台隐藏标签页。
 */
export function useNativeFileDrop(
  targetRef: Ref<HTMLElement | null>,
  handlers: {
    onOver?: (over: boolean, ev?: NativeFileDropEvent) => void
    onDrop: (paths: string[], ev: NativeFileDropEvent) => void | Promise<void>
  }
): void {
  let off: (() => void) | null = null

  onMounted(() => {
    off = window.api.onNativeFileDrop((ev) => {
      const el = targetRef.value
      if (ev.type === 'leave') {
        handlers.onOver?.(false, ev)
        return
      }
      const hit = isPointInsideVisibleElement(el, ev.x, ev.y)
      if (ev.type === 'enter' || ev.type === 'over') {
        handlers.onOver?.(hit, ev)
      } else if (ev.type === 'drop') {
        handlers.onOver?.(false, ev)
        if (hit && ev.paths.length > 0) {
          void handlers.onDrop(ev.paths, ev)
        }
      }
    })
  })

  onBeforeUnmount(() => {
    off?.()
    off = null
  })
}
