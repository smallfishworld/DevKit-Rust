import { resolve } from 'node:path'
import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

export default defineConfig({
  root: resolve(__dirname, 'src/renderer'),
  base: './',
  plugins: [vue()],
  resolve: {
    alias: [
      { find: '@renderer', replacement: resolve(__dirname, 'src/renderer/src') },
      { find: /^(\.\.\/)+resources\//, replacement: resolve(__dirname, '../resources') + '/' }
    ]
  },
  server: {
    port: 5173,
    strictPort: true
  },
  build: {
    outDir: resolve(__dirname, 'dist'),
    emptyOutDir: true,
    target: 'es2022',
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (!id.includes('node_modules')) return undefined
          if (id.includes('@xterm/')) return 'vendor-xterm'
          if (id.includes('@element-plus/icons-vue')) return 'vendor-ep-icons'
          if (id.includes('element-plus')) return 'vendor-element-plus'
          if (id.includes('/vue/') || id.includes('/@vue/') || id.includes('/pinia/') || id.includes('/vue-i18n/')) {
            return 'vendor-vue'
          }
          return undefined
        }
      }
    }
  }
})
