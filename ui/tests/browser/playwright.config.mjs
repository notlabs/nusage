import { defineConfig } from '@playwright/test'

const baseURL = 'http://127.0.0.1:' + process.env.GALLERY_PORT

export default defineConfig({
  testDir: '.',
  use: { baseURL, permissions: ['clipboard-read', 'clipboard-write'] },
  webServer: {
    command: 'nu --no-config-file ../../gallery/serve.nu',
    url: baseURL,
    reuseExistingServer: false
  }
})
