import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import test from "node:test"

const workflowPath = new URL("../../.github/workflows/macos-desktop.yml", import.meta.url)
const tauriConfigPath = new URL("../src-tauri/tauri.conf.json", import.meta.url)

test("macOS desktop builds run for dev pull requests, manual dispatches, and desktop tags", () => {
  const workflow = readFileSync(workflowPath, "utf8")

  assert.match(
    workflow,
    /^on:\n {2}pull_request:\n {4}branches: \[dev\]\n {2}workflow_dispatch:\n {2}push:\n {4}tags:\n {6}- "desktop-v\*"/m,
  )
  assert.match(workflow, /build-macos:\n[\s\S]*?runner: macos-15\n\s+target: aarch64-apple-darwin\n\s+artifact: CoWiki-macOS-arm64/)
  assert.match(workflow, /build-macos:\n[\s\S]*?runner: macos-15-intel\n\s+target: x86_64-apple-darwin\n\s+artifact: CoWiki-macOS-x86_64/)
  assert.match(workflow, /runs-on: \$\{\{ matrix\.runner \}\}/)
  assert.match(workflow, /targets: \$\{\{ matrix\.target \}\}/)
  assert.match(workflow, /run: npm ci/)
  assert.match(
    workflow,
    /run: npm run desktop:build -- --target \$\{\{ matrix\.target \}\} --bundles dmg/,
  )
})

test("arm64 and x86_64 DMGs are retained and desktop tags publish both with checksums", () => {
  const workflow = readFileSync(workflowPath, "utf8")

  assert.match(
    workflow,
    /uses: actions\/upload-artifact@v4\n\s+with:\n\s+name: \$\{\{ matrix\.artifact \}\}/,
  )
  assert.match(
    workflow,
    /path: web\/src-tauri\/target\/\$\{\{ matrix\.target \}\}\/release\/bundle\/dmg\/\*\.dmg/,
  )
  assert.match(workflow, /if-no-files-found: error/)
  assert.match(
    workflow,
    /release:\n\s+if: startsWith\(github\.ref, 'refs\/tags\/desktop-v'\)/,
  )
  assert.match(workflow, /release:[\s\S]*?permissions:\n\s+contents: write/)
  assert.match(
    workflow,
    /uses: actions\/download-artifact@v4\n\s+with:\n\s+pattern: CoWiki-macOS-\*/,
  )
  assert.match(workflow, /sha256sum \*\.dmg > SHA256SUMS-macos\.txt/)
  assert.ok(workflow.includes("GH_REPO: ${{ github.repository }}"))
  assert.match(workflow, /gh release view "\$GITHUB_REF_NAME"/)
  assert.match(
    workflow,
    /gh release create "\$GITHUB_REF_NAME" --verify-tag --generate-notes/,
  )
  assert.match(
    workflow,
    /gh release upload "\$GITHUB_REF_NAME" release-assets\/\*\.dmg release-assets\/SHA256SUMS-macos\.txt --clobber/,
  )
  assert.ok(workflow.includes("unsigned and unnotarized"))
})

test("Tauri bundling is enabled", () => {
  const config = JSON.parse(readFileSync(tauriConfigPath, "utf8"))

  assert.equal(config.bundle.active, true)
})
