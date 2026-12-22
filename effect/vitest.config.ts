import { defineConfig } from "vitest/config"

export default defineConfig({
  test: {
    include: ["test/**/*.test.ts"],
    // Each test starts nus several times, which is slow on a busy machine.
    testTimeout: 60_000
  }
})
