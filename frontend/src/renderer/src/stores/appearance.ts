import { computed, onScopeDispose, reactive, ref, watch } from 'vue'
import { defineStore } from 'pinia'
import {
  DEFAULT_APPEARANCE_SETTINGS,
  uiThemeFromTerminal,
  type AppearanceSettings,
  type TerminalTheme
} from '../../../shared/theme'
import { DEVKIT_TERMINAL_THEME, applyUiTheme, themeRegistry } from '../theme'

const APPEARANCE_CACHE_KEY = 'devkit.appearance.v1'

function readCachedAppearance(): AppearanceSettings {
  const base: AppearanceSettings = { ...DEFAULT_APPEARANCE_SETTINGS }
  try {
    const raw = window.localStorage.getItem(APPEARANCE_CACHE_KEY)
    if (!raw) return base
    const parsed = JSON.parse(raw) as Partial<AppearanceSettings> | null
    if (parsed?.followSystem === true) base.followSystem = true
    if (parsed && typeof parsed.terminalTheme === 'string' && themeRegistry.getTerminal(parsed.terminalTheme)) {
      base.terminalTheme = parsed.terminalTheme
    }
  } catch {
    // 缓存损坏时回退默认主题
  }
  return base
}

function writeCachedAppearance(settings: AppearanceSettings): void {
  try {
    window.localStorage.setItem(APPEARANCE_CACHE_KEY, JSON.stringify({
      followSystem: settings.followSystem,
      terminalTheme: settings.terminalTheme
    }))
  } catch {
    // 忽略受限环境写入失败
  }
}

export const useAppearanceStore = defineStore('appearance', () => {
  const settings = reactive<AppearanceSettings>(readCachedAppearance())
  const initialized = ref(false)

  const terminalThemes = themeRegistry.listTerminal()
  const systemColor = window.matchMedia('(prefers-color-scheme: dark)')
  const systemDark = ref(systemColor.matches)
  const onSystemColor = (event: MediaQueryListEvent): void => { systemDark.value = event.matches }
  systemColor.addEventListener('change', onSystemColor)
  onScopeDispose(() => systemColor.removeEventListener('change', onSystemColor))

  const terminalTheme = computed<TerminalTheme>(
    () => themeRegistry.getTerminal(settings.followSystem
      ? systemDark.value ? 'devkit-default' : 'solarized-light'
      : settings.terminalTheme) ?? DEVKIT_TERMINAL_THEME
  )

  function applyCurrentUiTheme(): void {
    applyUiTheme(uiThemeFromTerminal(terminalTheme.value))
  }

  // 启动首帧同步应用缓存的主题色，避免深浅色闪烁
  applyCurrentUiTheme()
  watch(terminalTheme, applyCurrentUiTheme, { flush: 'sync' })

  async function persist(): Promise<void> {
    writeCachedAppearance(settings)
    try {
      await window.api.invoke('settings', 'appearance:set', 'global', { ...settings })
    } catch (error) {
      console.warn('[appearance] 保存设置失败:', error)
    }
  }

  async function init(): Promise<void> {
    if (initialized.value) return

    try {
      const saved = (await window.api.invoke(
        'settings',
        'appearance:get',
        'global'
      )) as Partial<AppearanceSettings> | null
      if (saved?.followSystem === true) settings.followSystem = true
      else if (saved?.followSystem === false) settings.followSystem = false
      if (saved && typeof saved.terminalTheme === 'string' && themeRegistry.getTerminal(saved.terminalTheme)) {
        settings.terminalTheme = saved.terminalTheme
      }
      writeCachedAppearance(settings)
    } catch (error) {
      console.warn('[appearance] 读取设置失败，使用默认主题:', error)
    }

    applyCurrentUiTheme()
    initialized.value = true
  }

  function setTerminalTheme(id: string): void {
    if (!themeRegistry.getTerminal(id)) return
    settings.terminalTheme = id
    settings.followSystem = false
    void persist()
  }

  function followSystem(): void {
    settings.followSystem = true
    void persist()
  }

  return {
    settings,
    initialized,
    terminalThemes,
    terminalTheme,
    init,
    setTerminalTheme,
    followSystem
  }
})
