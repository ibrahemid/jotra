import { describe, it, expect } from "vitest";
import {
  allowCoversText,
  CHAT_MODEL_HELP,
  cleanUpSendsText,
  connectionConsentText,
  consentRouteOf,
  DICTATION_APP_SENDS,
  dictationConsentText,
  REWRITE_MODEL_HELP,
  rewriteConsentText,
  sendRouteOf,
} from "../../lib/ai-sends";

const SENDS =
  "Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it. " +
  "Rewrite sends the text you rewrite and any instruction you type for it, and dictation clean-up sends the text you dictate.";

describe("consentRouteOf", () => {
  it("reads a public address as hosted", () => {
    expect(consentRouteOf({ is_private_network: false, sends_key: true })).toBe("hosted");
    expect(consentRouteOf(null)).toBe("hosted");
  });

  it("tells a private address the key goes to from one it does not", () => {
    expect(consentRouteOf({ is_private_network: true, sends_key: true })).toBe(
      "local_network_with_key",
    );
    expect(consentRouteOf({ is_private_network: true, sends_key: false })).toBe("local_network");
    expect(consentRouteOf({ is_private_network: true })).toBe("local_network");
  });
});

describe("connectionConsentText", () => {
  it("names what every app on the connection sends, and the key, for a hosted address", () => {
    expect(connectionConsentText("api.deepseek.com", "hosted")).toBe(
      `${SENDS} All of it goes to api.deepseek.com with your API key. Jotra also sends the key on its own to check the host is reachable. The check sends no text.`,
    );
  });

  it("names no key for a private address the key does not go to", () => {
    const text = connectionConsentText("192.168.1.20:11434", "local_network");
    expect(text).toBe(
      `${SENDS} All of it goes to 192.168.1.20:11434 on your local network. Jotra also checks the address is reachable. The check sends no text.`,
    );
    expect(text).not.toContain("API key");
  });

  it("names the key for a private address it goes to", () => {
    expect(connectionConsentText("192.168.1.20", "local_network_with_key")).toBe(
      `${SENDS} All of it goes to 192.168.1.20 on your local network with your API key. Jotra also sends the key on its own to check the address is reachable. The check sends no text.`,
    );
  });
});

describe("rewriteConsentText", () => {
  it("names the selection and the typed instruction", () => {
    expect(rewriteConsentText(null, "hosted")).toBe(
      "The text you rewrite and any instruction you type for it are sent with your API key. Jotra also sends the key on its own to check the host is reachable. The check sends no text. Send allows this host from now on for Chat and dictation clean-up too, when they are on. Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it. Dictation clean-up sends the text you dictate.",
    );
  });

  it("names the whole document and its length when nothing is selected", () => {
    expect(rewriteConsentText(120, "local_network")).toBe(
      "No text is selected, so the whole document (120 characters) and any instruction you type for it are sent to this address on your local network. Jotra also checks the address is reachable. The check sends no text. Send allows this host from now on for Chat and dictation clean-up too, when they are on. Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it. Dictation clean-up sends the text you dictate.",
    );
  });
});

describe("CHAT_MODEL_HELP", () => {
  it("names what chat sends and where it can go", () => {
    expect(CHAT_MODEL_HELP).toBe(
      "Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it. All of it goes to a model you choose: one on this computer, or a provider with your key.",
    );
  });
});

describe("allowCoversText", () => {
  it("names the other features an allow from the rewrite sheet covers and what each sends", () => {
    expect(allowCoversText("rewrite")).toBe(
      "Send allows this host from now on for Chat and dictation clean-up too, when they are on. Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it. Dictation clean-up sends the text you dictate.",
    );
  });

  it("names what chat sends, the other features an allow from the chat sheet covers and what each sends", () => {
    expect(allowCoversText("chat")).toBe(
      "Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it. Send allows this host from now on for Rewrite and dictation clean-up too, when they are on. Rewrite sends the text you rewrite and any instruction you type for it, and dictation clean-up sends the text you dictate.",
    );
  });
});

describe("sendRouteOf", () => {
  it("reads a server on this computer apart from the consent routes", () => {
    expect(sendRouteOf({ is_hosted: false, is_private_network: false, sends_key: false })).toBe(
      "this_computer",
    );
    expect(sendRouteOf({ is_hosted: true, is_private_network: false, sends_key: true })).toBe("hosted");
    expect(sendRouteOf({ is_hosted: true, is_private_network: true, sends_key: true })).toBe(
      "local_network_with_key",
    );
  });
});

describe("cleanUpSendsText", () => {
  it("names the host and how the text goes on each route", () => {
    expect(cleanUpSendsText("localhost:11434", "this_computer")).toBe(
      "Sends the text you dictate to localhost:11434.",
    );
    expect(cleanUpSendsText("api.deepseek.com", "hosted")).toBe(
      "Sends the text you dictate to api.deepseek.com with your API key.",
    );
    expect(cleanUpSendsText("192.168.1.20", "local_network")).toBe(
      "Sends the text you dictate to 192.168.1.20 on your local network.",
    );
    expect(cleanUpSendsText("192.168.1.20", "local_network_with_key")).toBe(
      "Sends the text you dictate to 192.168.1.20 on your local network with your API key.",
    );
  });
});

describe("dictationConsentText", () => {
  it("names the audio, the transcript tail and the key only when one goes", () => {
    expect(dictationConsentText("api.groq.com", true)).toBe(
      "The audio you dictate and the end of the text heard so far are sent to api.groq.com with your API key.",
    );
    expect(dictationConsentText("192.168.1.20", false)).toBe(
      "The audio you dictate and the end of the text heard so far are sent to 192.168.1.20.",
    );
  });
});

describe("app card sends", () => {
  it("names what rewrite sends and where it can go", () => {
    expect(REWRITE_MODEL_HELP).toBe(
      "Rewrite sends the text you rewrite and any instruction you type for it to a model you choose: one on this computer, or a provider with your key.",
    );
  });

  it("names what dictation sends through an API and through clean-up", () => {
    expect(DICTATION_APP_SENDS).toBe(
      "Through an API, it sends the audio you dictate and the end of the text heard so far to the service you choose, with your key when it takes one. Clean-up sends the text you dictate to the AI connection.",
    );
  });
});
