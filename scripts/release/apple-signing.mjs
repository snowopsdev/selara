import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { copyFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createSigningKeychain, deleteSigningKeychain, registerSigningKeychain } from "./keychain-search-list.mjs";

// Child-process errors can contain the full command, including passwords.
// Report only fixed categories, never arguments, output, or the original error.
function failureReason(error) {
  if (error?.code === "ETIMEDOUT") return "timed out";
  const diagnostic = [error?.stderr, error?.stdout].map(output => output?.toString()).join("\n");
  if (/agreement|contract.*(?:expired|pending)/i.test(diagnostic)) return "check Apple Developer agreements";
  if (/\b401\b|invalid credentials|app-specific password/i.test(diagnostic)) return "Apple authentication rejected";
  if (/\b403\b|forbidden/i.test(diagnostic)) return "Apple access denied for this team";
  if (/MAC verification failed|unable to decode/i.test(diagnostic)) return "check certificate format and password";
  if (/timestamp service/i.test(diagnostic)) return "timestamp service unavailable";
  if (/errSecInternalComponent|User interaction is not allowed/i.test(diagnostic)) return "check keychain access";
  if (/unable to build chain|certificate.*(?:expired|revoked)/i.test(diagnostic)) return "check signing certificate and trust chain";
  if (/no identity found|identity.*not found/i.test(diagnostic)) return "check identity and private key";
  return "check signing configuration and Apple service availability";
}

// Validate actual private-key access and notarization authentication before a
// long build. Never print subprocess arguments containing secret passwords.
export function validateAppleCredentials(environment) {
  const directory = mkdtempSync(join(tmpdir(), "selara-apple-preflight-"));
  const keychain = join(directory, "preflight.keychain-db");
  const certificate = join(directory, "certificate.p12");
  const password = randomBytes(32).toString("hex");
  const run = (program, args) => execFileSync(program, args, { stdio: "pipe", timeout: 60_000 });
  let stage = "creating temporary keychain";
  try {
    writeFileSync(certificate, Buffer.from(environment.APPLE_CERTIFICATE, "base64"), { mode: 0o600 });
    createSigningKeychain(keychain, password);
    run("security", ["unlock-keychain", "-p", password, keychain]);
    stage = "importing signing certificate";
    run("security", ["import", certificate, "-k", keychain, "-P", environment.APPLE_CERTIFICATE_PASSWORD, "-T", "/usr/bin/codesign"]);
    stage = "granting signing key access";
    run("security", ["set-key-partition-list", "-S", "apple-tool:,apple:,codesign:", "-s", "-k", password, keychain]);
    // codesign needs search-list membership even with --keychain. Serialize
    // updates with CLI packaging; deletion removes only this temporary entry.
    registerSigningKeychain(keychain);
    const probe = join(directory, "probe");
    copyFileSync("/usr/bin/true", probe);
    stage = "signing and timestamping probe";
    run("codesign", ["--force", "--timestamp", "--options", "runtime", "--sign", environment.APPLE_SIGNING_IDENTITY, "--keychain", keychain, probe]);
    stage = "verifying probe signature";
    run("codesign", ["--verify", "--strict", probe]);
    stage = "checking notarization access";
    if (environment.APPLE_ID) run("xcrun", ["notarytool", "history", "--apple-id", environment.APPLE_ID, "--password", environment.APPLE_PASSWORD, "--team-id", environment.APPLE_TEAM_ID, "--output-format", "json"]);
  } catch (error) {
    throw new Error(`Apple signing/notarization preflight failed while ${stage} (${failureReason(error)})`);
  }
  finally {
    try { deleteSigningKeychain(keychain); } catch { /* May not have been created. */ }
    rmSync(directory, { recursive: true, force: true });
  }
}
