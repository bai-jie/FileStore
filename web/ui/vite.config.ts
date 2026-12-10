import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'
import { viteSingleFile } from 'vite-plugin-singlefile'

// 构建成一个自包含的 index.html，由服务端嵌进二进制。
// 开发时 `npm run dev`，接口请求转发给本机运行的 filestore serve。
export default defineConfig({
  plugins: [react(), viteSingleFile()],
  server: { proxy: { '/api': { target: 'http://127.0.0.1:8080', changeOrigin: false } } },
})
