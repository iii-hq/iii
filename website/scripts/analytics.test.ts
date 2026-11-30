import assert from "node:assert/strict"
import { test } from "node:test"
import { detectInstallCommandType } from "../lib/analytics"

test("detectInstallCommandType recognizes the standard curl installer", () => {
  assert.equal(detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh"), "curl")
  assert.equal(detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/0.27.0.sh | sh"), "curl")
  assert.equal(detectInstallCommandType("curl -fsSL https://install.iii.dev/iii/main/install.sh | sh"), "curl")
})

test("detectInstallCommandType distinguishes non-interactive CI installs", () => {
  assert.equal(
    detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh -s -- --non-interactive"),
    "curl_ci",
  )
  assert.equal(
    detectInstallCommandType("curl -fsSL https://iii.dev/registry/install/iii/latest.sh | III_NON_INTERACTIVE=1 sh"),
    "curl_ci",
  )
})

test("detectInstallCommandType recognizes PowerShell installers", () => {
  assert.equal(detectInstallCommandType("irm https://iii.dev/registry/install/iii/latest.ps1 | iex"), "powershell")
  assert.equal(
    detectInstallCommandType(
      "$env:III_NON_INTERACTIVE = '1'; irm https://iii.dev/registry/install/iii/latest.ps1 | iex",
    ),
    "powershell",
  )
})

test("detectInstallCommandType recognizes iii project init scaffolding", () => {
  assert.equal(detectInstallCommandType("iii project init my-app && cd my-app"), "cli_init")
  assert.equal(detectInstallCommandType("iii project init quickstart --template quickstart"), "cli_init")
})

test("detectInstallCommandType ignores unrelated prose and code snippets", () => {
  assert.equal(detectInstallCommandType(""), null)
  assert.equal(detectInstallCommandType("More application. Less infrastructure."), null)
  assert.equal(detectInstallCommandType("iii call math::add a=2 b=3"), null)
  assert.equal(detectInstallCommandType("npm install iii-sdk"), null)
})
