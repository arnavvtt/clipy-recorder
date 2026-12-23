import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const read = (file: string) => readFileSync(new URL(`../${file}`, import.meta.url), "utf8");

describe("the Windows installer", () => {
  it("carries Clipy's icon instead of the NSIS globe", () => {
    const { bundle } = JSON.parse(read("src-tauri/tauri.conf.json"));
    // `pnpm tauri:icon` writes it before every Windows build, from app-icon.svg.
    expect(bundle.windows.nsis.installerIcon).toBe("icons/icon.ico");
    expect(bundle.icon).toContain(bundle.windows.nsis.installerIcon);
    expect(read("package.json")).toContain("tauri icon src-tauri/app-icon.svg");
  });
});
