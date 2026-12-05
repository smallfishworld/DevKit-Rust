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

const dragPathCache = new WeakMap<File, string>()
let lastDroppedPaths: string[] = []

if (isTauriRuntime()) {
  void getCurrentWindow()
    .onDragDropEvent((event) => {
      if (event.payload.type === 'drop') {
        lastDroppedPaths = event.payload.paths ?? []
      }
    })
    .catch(() => {})
}

export const api = {
  platform: detectPlatform(),

  invoke(tool: string, action: string, panelId: string, payload?: unknown): Promise<unknown> {
    if (!isTauriRuntime()) {
      return Promise.reject(new Error(`Tauri runtime unavailable for ${tool}:${action}`))
    }
    return invoke('tool_invoke', {
      req: {
        tool,
        action,
        panelId,
        payload: payload ?? null
      }
    })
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

  on(
    tool: string,
    panelId: string,
    type: string,
    listener: (payload: unknown) => void
  ): () => void {
    if (!isTauriRuntime()) return () => {}
    let disposed = false
    let unlisten: UnlistenFn | null = null
    void listen<ToolEvent>('tool:event', (event) => {
      if (disposed) return
      const ev = event.payload
      if (ev && ev.tool === tool && ev.panelId === panelId && ev.type === type) {
        listener(ev.payload)
      }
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

  win: {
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
          version: '0.1.0-mvp',
          electron: 'tauri-2',
          chrome: 'webview',
          node: 'rust',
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
