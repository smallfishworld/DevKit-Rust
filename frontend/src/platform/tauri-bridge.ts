import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { getCurrentWindow } from '@tauri-apps/api/window'
import type { TabWindowCommand, ToolEvent, WinInfo, WorkbenchVisibility } from '../shared/types'

function detectPlatform(): string {
  if (typeof navigator === 'undefined') return 'linux'
  const ua = (navigator.userAgent || navigator.platform || '').toLowerCase()
  if (ua.includes('win')) return 'win32'
  if (ua.includes('mac')) return 'darwin'
  return 'linux'
}

function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
}

export interface NativeFileDropEvent {
  type: 'enter' | 'over' | 'drop' | 'leave'
  paths: string[]
  x: number
  y: number
}

const dragPathCache = new WeakMap<File, string>()
let lastDroppedPaths: string[] = []
let activeDragPaths: string[] = []
const nativeDropListeners = new Set<(ev: NativeFileDropEvent) => void>()

function emitNativeDrop(ev: NativeFileDropEvent): void {
  for (const fn of nativeDropListeners) {
    try {
      fn(ev)
    } catch {
      /* ignore */
    }
  }
}

// 单例全局事件总线：启动时一次性挂载，避免每个面板挂载时异步 listen 竞态导致丢帧
const eventListeners = new Map<string, Set<(payload: unknown) => void>>()
let globalEventReady = false

function eventKey(tool: string, panelId: string, type: string): string {
  return `${tool}\0${panelId}\0${type}`
}

function ensureGlobalEventBus(): void {
  if (globalEventReady || !isTauriRuntime()) return
  globalEventReady = true
  void listen<ToolEvent>('tool:event', (event) => {
    const ev = event.payload
    if (!ev) return
    const set = eventListeners.get(eventKey(ev.tool, ev.panelId, ev.type))
    if (!set || set.size === 0) return
    for (const fn of set) {
      fn(ev.payload)
    }
  }).catch(() => {
    globalEventReady = false
  })
}

// 按 (tool, panelId) 维护严格串行的写入保序队列，彻底避免快速击键并发 IPC 乱序或丢字
const writeChains = new Map<string, Promise<unknown>>()

if (isTauriRuntime()) {
  ensureGlobalEventBus()
  const myLabel = getCurrentWindow().label
  // 由 Rust 端 WindowEvent::DragDrop 统一按窗口 scale_factor 换算为逻辑像素后推送，覆盖主窗口与独立分窗
  void listen<NativeFileDropEvent & { windowLabel?: string }>('native:file-drop', (event) => {
    const payload = event.payload
    if (!payload) return
    if (payload.windowLabel && payload.windowLabel !== myLabel) return
    if (payload.type === 'enter') {
      activeDragPaths = payload.paths ?? []
      emitNativeDrop({ ...payload, paths: activeDragPaths })
    } else if (payload.type === 'over') {
      emitNativeDrop({ ...payload, paths: activeDragPaths })
    } else if (payload.type === 'drop') {
      const paths = payload.paths ?? []
      lastDroppedPaths = paths
      activeDragPaths = []
      emitNativeDrop({ ...payload, paths })
    } else if (payload.type === 'leave') {
      activeDragPaths = []
      emitNativeDrop({ type: 'leave', paths: [], x: -1, y: -1 })
    }
  }).catch(() => {})
}

export const api = {
  platform: detectPlatform(),

  invoke(tool: string, action: string, panelId: string, payload?: unknown): Promise<unknown> {
    if (!isTauriRuntime()) {
      return Promise.reject(new Error(`Tauri runtime unavailable for ${tool}:${action}`))
    }
    const call = (): Promise<unknown> =>
      invoke('tool_invoke', {
        req: {
          tool,
          action,
          panelId,
          payload: payload ?? null
        }
      })

    if (action === 'write') {
      const key = `${tool}\0${panelId}`
      const prev = writeChains.get(key) ?? Promise.resolve()
      const next = prev.catch(() => {}).then(call)
      writeChains.set(key, next)
      void next.finally(() => {
        if (writeChains.get(key) === next) writeChains.delete(key)
      })
      return next
    }
    return call()
  },

  dragPath(file: File): string {
    const cached = dragPathCache.get(file)
    if (cached) return cached
    const matched = lastDroppedPaths.find(
      (p) => p.endsWith('/' + file.name) || p.endsWith('\\' + file.name)
    )
    if (matched) {
      dragPathCache.set(file, matched)
      return matched
    }
    return ''
  },

  onNativeFileDrop(listener: (ev: NativeFileDropEvent) => void): () => void {
    nativeDropListeners.add(listener)
    return () => {
      nativeDropListeners.delete(listener)
    }
  },

  on(
    tool: string,
    panelId: string,
    type: string,
    listener: (payload: unknown) => void
  ): () => void {
    if (!isTauriRuntime()) return () => {}
    ensureGlobalEventBus()
    const key = eventKey(tool, panelId, type)
    let set = eventListeners.get(key)
    if (!set) {
      set = new Set()
      eventListeners.set(key, set)
    }
    set.add(listener)
    return () => {
      const cur = eventListeners.get(key)
      if (!cur) return
      cur.delete(listener)
      if (cur.size === 0) eventListeners.delete(key)
    }
  },

  win: {
    showMain(): void {
      if (isTauriRuntime()) void invoke('win_show_main').catch(() => {})
    },
    minimize(): void {
      if (isTauriRuntime()) void getCurrentWindow().minimize()
    },
    toggleMaximize(): void {
      if (isTauriRuntime()) void getCurrentWindow().toggleMaximize()
    },
    close(): void {
      if (isTauriRuntime()) void getCurrentWindow().close()
    },
    info(): Promise<WinInfo> {
      if (!isTauriRuntime()) {
        return Promise.resolve({
          version: '0.1.0',
          tauri: '2.x',
          webview: 'WebView',
          rust: 'Rust',
          platform: detectPlatform()
        })
      }
      return invoke<WinInfo>('win_info')
    },
    onMaxChange(cb: (maximized: boolean) => void): () => void {
      if (!isTauriRuntime()) return () => {}
      let disposed = false
      let unlisten: UnlistenFn | null = null
      const win = getCurrentWindow()
      void win
        .onResized(() => {
          if (disposed) return
          void win.isMaximized().then((m) => {
            if (!disposed) cb(m)
          })
        })
        .then((fn) => {
          if (disposed) fn()
          else unlisten = fn
        })
      return () => {
        disposed = true
        if (unlisten) {
          unlisten()
          unlisten = null
        }
      }
    },
    tabWindow(name: string, command: TabWindowCommand): void {
      if (isTauriRuntime()) {
        void invoke('win_tab_window', { name, command }).catch(() => {})
      }
    },
    onTabWindowClosed(cb: (name: string, closeWorkbench: boolean) => void): () => void {
      if (!isTauriRuntime()) return () => {}
      let disposed = false
      let unlisten: UnlistenFn | null = null
      void listen<{ name: string; closeWorkbench: boolean }>('win:tab-window-closed', (ev) => {
        if (!disposed && ev.payload) cb(ev.payload.name, ev.payload.closeWorkbench)
      }).then((fn) => {
        if (disposed) fn()
        else unlisten = fn
      })
      return () => {
        disposed = true
        if (unlisten) {
          unlisten()
          unlisten = null
        }
      }
    },
    onWorkbenchVisibility(cb: (visibility: WorkbenchVisibility) => void): () => void {
      if (!isTauriRuntime()) return () => {}
      let disposed = false
      let unlisten: UnlistenFn | null = null
      void listen<WorkbenchVisibility>('win:workbench-visibility', (ev) => {
        if (!disposed && ev.payload) cb(ev.payload)
      }).then((fn) => {
        if (disposed) fn()
        else unlisten = fn
      })
      return () => {
        disposed = true
        if (unlisten) {
          unlisten()
          unlisten = null
        }
      }
    },
    readClipboard(): Promise<string> {
      if (!isTauriRuntime()) {
        return navigator.clipboard?.readText().catch(() => '') ?? Promise.resolve('')
      }
      return invoke<string>('win_clipboard_read')
    },
    writeClipboard(text: string): Promise<boolean> {
      if (!isTauriRuntime()) {
        return (
          navigator.clipboard
            ?.writeText(text)
            .then(() => true)
            .catch(() => false) ?? Promise.resolve(false)
        )
      }
      return invoke<boolean>('win_clipboard_write', { text })
    }
  }
}

export type DevKitApi = typeof api

if (typeof window !== 'undefined' && !window.api) {
  window.api = api
}
