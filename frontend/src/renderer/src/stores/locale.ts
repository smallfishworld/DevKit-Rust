import { defineStore } from 'pinia'
import { DEFAULT_APP_LOCALE, sanitizeAppLocale, type AppLocale } from '../../../shared/locale'
import { setI18nLocale } from '../i18n'

const LOCALE_CACHE_KEY = 'devkit.locale.v1'

function readCachedLocale(): AppLocale {
  try {
    const raw = window.localStorage.getItem(LOCALE_CACHE_KEY)
    if (raw) return sanitizeAppLocale(raw)
  } catch {
    // localStorage 不可用时回退默认语言
  }
  return DEFAULT_APP_LOCALE
}

function writeCachedLocale(locale: AppLocale): void {
  try {
    window.localStorage.setItem(LOCALE_CACHE_KEY, locale)
  } catch {
    // 忽略受限环境写入失败
  }
}

export const useLocaleStore = defineStore('locale', {
  state: () => ({
    locale: DEFAULT_APP_LOCALE as AppLocale,
    initialized: false,
    saveSequence: 0
  }),
  actions: {
    apply(locale: AppLocale): void {
      this.locale = locale
      setI18nLocale(locale)
      writeCachedLocale(locale)
    },
    bootstrapFromCache(): void {
      this.apply(readCachedLocale())
    },
    async init(): Promise<void> {
      if (this.initialized) return
      const seqAtStart = this.saveSequence
      try {
        const saved = await window.api.invoke('settings', 'locale:get', 'app')
        if (seqAtStart === this.saveSequence) {
          this.apply(sanitizeAppLocale(saved))
        }
      } catch {
        // 保持缓存或默认语言
      } finally {
        this.initialized = true
      }
    },
    async setLocale(value: AppLocale): Promise<void> {
      const locale = sanitizeAppLocale(value)
      const sequence = ++this.saveSequence
      this.apply(locale)
      try {
        const saved = sanitizeAppLocale(await window.api.invoke('settings', 'locale:set', 'app', locale))
        if (sequence === this.saveSequence) this.apply(saved)
      } catch {
        // Keep the requested language for this session even if persistence fails.
      }
    }
  }
})
