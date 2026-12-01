// Builds, signs and publishes the current version as a GitHub release, from this PC:
//   the Windows installer (+ latest.json, which installed copies read to update) and
//   the Android APK (which the phone app downloads to update itself).
//
// Needs, on this PC only (never committed):
//   %USERPROFILE%\.tauri\studymed.key (+ .password)      updater signing key
//   %USERPROFILE%\.android\studymed-release.jks          APK signing key, via
//   src-tauri\gen\android\keystore.properties
//   GitHub CLI (gh), signed in to the account that owns the repository.
//
//   npm run publish            -> publishes the version in tauri.conf.json
import { execSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

const REPO = "fieldchar000/StudyMed";
const root = process.cwd();
const sh = (cmd, opts = {}) => execSync(cmd, { stdio: "inherit", ...opts });
const version = JSON.parse(readFileSync("src-tauri/tauri.conf.json", "utf8")).version;
const tag = `v${version}`;
const out = join(root, "release", version);

// Refuse to publish something that isn't committed and pushed.
const dirty = execSync("git status --porcelain", { encoding: "utf8" }).trim();
if (dirty) throw new Error("Commit your changes first:\n" + dirty);
try {
  execSync(`gh release view ${tag} --repo ${REPO}`, { stdio: "ignore" });
  throw new Error(`${tag} is already published. Bump the version (npm run release) first.`);
} catch (e) {
  if (String(e.message).includes("already published")) throw e;
}

const keyFile = join(homedir(), ".tauri", "studymed.key");
const env = {
  ...process.env,
  TAURI_SIGNING_PRIVATE_KEY: readFileSync(keyFile, "utf8"),
  TAURI_SIGNING_PRIVATE_KEY_PASSWORD: readFileSync(keyFile + ".password", "utf8"),
};
if (!existsSync("src-tauri/gen/android/keystore.properties")) throw new Error("src-tauri/gen/android/keystore.properties is missing");

rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });

console.log(`\n== Testing`);
sh("cargo test --release", { cwd: "src-tauri" });

console.log(`\n== Windows ${version}`);
sh("npx tauri build", { env });
const nsisDir = "src-tauri/target/release/bundle/nsis";
const setup = `StudyMed_${version}_x64-setup.exe`;
copyFileSync(join(nsisDir, setup), join(out, setup));
const msi = readdirSync("src-tauri/target/release/bundle/msi").find((f) => f.startsWith(`StudyMed_${version}`) && f.endsWith(".msi"));
if (msi) copyFileSync(join("src-tauri/target/release/bundle/msi", msi), join(out, msi));
const signature = readFileSync(join(nsisDir, setup + ".sig"), "utf8");
writeFileSync(
  join(out, "latest.json"),
  JSON.stringify(
    {
      version,
      notes: `StudyMed ${version}`,
      pub_date: new Date().toISOString(),
      platforms: {
        "windows-x86_64": { signature, url: `https://github.com/${REPO}/releases/download/${tag}/${setup}` },
      },
    },
    null,
    2,
  ),
);

console.log(`\n== Android ${version}`);
// The Tauri CLI's last step symlinks the library into the Android project, which Windows
// only allows in Developer Mode; copy it instead and let Gradle finish.
try {
  sh("npx tauri android build --apk --target aarch64");
} catch {
  console.log("(continuing without the symlink step)");
}
const jni = "src-tauri/gen/android/app/src/main/jniLibs/arm64-v8a";
mkdirSync(jni, { recursive: true });
copyFileSync("src-tauri/target/aarch64-linux-android/release/libstudymed_lib.so", join(jni, "libstudymed_lib.so"));
sh(`${process.platform === "win32" ? ".\\gradlew.bat" : "./gradlew"} assembleArm64Release -x rustBuildArm64Release --console=plain`, {
  cwd: "src-tauri/gen/android",
});
const apkDir = "src-tauri/gen/android/app/build/outputs/apk/arm64/release";
const apkFile = readdirSync(apkDir).find((f) => f.endsWith(".apk") && !f.includes("unsigned"));
if (!apkFile) throw new Error("The APK wasn't signed: check keystore.properties");
const apk = `StudyMed_${version}_android-arm64.apk`;
copyFileSync(join(apkDir, apkFile), join(out, apk));
// Gradle touches this file's mode on Windows; keep the tree clean.
execSync("git checkout -- src-tauri/gen/android/gradlew", { stdio: "ignore" });

console.log(`\n== Publishing ${tag}`);
const files = readdirSync(out).map((f) => `"${join(out, f)}"`).join(" ");
sh(
  `gh release create ${tag} ${files} --repo ${REPO} --title "StudyMed ${version}" --notes "Windows: download ${setup} below. Android: download ${apk} on your phone. Installed copies update themselves."`,
);
console.log(`\nPublished https://github.com/${REPO}/releases/tag/${tag}`);
