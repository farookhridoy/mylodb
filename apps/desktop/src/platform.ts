/** Which system the app runs on, for the texts that name something of the system. */
export type Os = "mac" | "windows" | "linux";
export const os = (): Os => /Mac/i.test(navigator.platform) ? "mac" : /Win/i.test(navigator.platform) ? "windows" : "linux";

/** Where the system keeps passwords: in a sentence, and short. */
export const passwordStore = (): { full: string; short: string } => ({
  mac: { full: "the macOS Keychain", short: "the Keychain" },
  windows: { full: "the Windows Credential Manager", short: "the Credential Manager" },
  linux: { full: "the system's password store (GNOME Keyring or KWallet)", short: "the system's password store" },
})[os()];
