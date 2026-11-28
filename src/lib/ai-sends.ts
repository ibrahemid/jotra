const CHAT_SENDS =
  "Chat sends your messages, the conversation's earlier messages, and the text of each file it can read, the file in front included. It names a file in your folder by its path there, and a file outside your folder by its name and the name of the folder that holds it.";

const REWRITE_INSTRUCTION = "any instruction you type for it";

const REWRITE_SENDS = `the text you rewrite and ${REWRITE_INSTRUCTION}`;

const CLEAN_UP_SENDS = "the text you dictate";

const REWRITE_AND_CLEAN_UP_SEND = `Rewrite sends ${REWRITE_SENDS}, and dictation clean-up sends ${CLEAN_UP_SENDS}.`;

const DICTATION_API_SENDS = "the audio you dictate and the end of the text heard so far";

const MODEL_CHOICE = "a model you choose: one on this computer, or a provider with your key";

const HOSTED_CHECK =
  "Jotra also sends the key on its own to check the host is reachable. The check sends no text.";

const PRIVATE_CHECK = "Jotra also checks the address is reachable. The check sends no text.";

const PRIVATE_CHECK_WITH_KEY =
  "Jotra also sends the key on its own to check the address is reachable. The check sends no text.";

export type ConsentRoute = "hosted" | "local_network" | "local_network_with_key";

const CHECK: Record<ConsentRoute, string> = {
  hosted: HOSTED_CHECK,
  local_network: PRIVATE_CHECK,
  local_network_with_key: PRIVATE_CHECK_WITH_KEY,
};

export function consentRouteOf(
  endpoint: { is_private_network: boolean; sends_key?: boolean } | null | undefined,
): ConsentRoute {
  if (!endpoint?.is_private_network) return "hosted";
  return endpoint.sends_key === true ? "local_network_with_key" : "local_network";
}

export type SendRoute = ConsentRoute | "this_computer";

export function sendRouteOf(endpoint: {
  is_hosted: boolean;
  is_private_network: boolean;
  sends_key?: boolean;
}): SendRoute {
  return endpoint.is_hosted ? consentRouteOf(endpoint) : "this_computer";
}

export function destination(host: string, route: SendRoute): string {
  return {
    this_computer: host,
    hosted: `${host} with your API key`,
    local_network: `${host} on your local network`,
    local_network_with_key: `${host} on your local network with your API key`,
  }[route];
}

export type AllowingFeature = "chat" | "rewrite";

const ALSO_ALLOWED: Record<AllowingFeature, string> = {
  chat: "Rewrite and dictation clean-up",
  rewrite: "Chat and dictation clean-up",
};

const ALSO_SENT: Record<AllowingFeature, string> = {
  chat: REWRITE_AND_CLEAN_UP_SEND,
  rewrite: `${CHAT_SENDS} Dictation clean-up sends ${CLEAN_UP_SENDS}.`,
};

export function allowCoversText(feature: AllowingFeature): string {
  const covers = `Send allows this host from now on for ${ALSO_ALLOWED[feature]} too, when they are on. ${ALSO_SENT[feature]}`;
  return feature === "chat" ? `${CHAT_SENDS} ${covers}` : covers;
}

export function connectionConsentText(host: string, route: ConsentRoute): string {
  return `${CHAT_SENDS} ${REWRITE_AND_CLEAN_UP_SEND} All of it goes to ${destination(host, route)}. ${CHECK[route]}`;
}

export function rewriteConsentText(wholeDocument: number | null, route: ConsentRoute): string {
  const what =
    wholeDocument === null
      ? `The text you rewrite and ${REWRITE_INSTRUCTION} are sent`
      : `No text is selected, so the whole document (${wholeDocument} characters) and ${REWRITE_INSTRUCTION} are sent`;
  const where = {
    hosted: "with your API key",
    local_network: "to this address on your local network",
    local_network_with_key: "to this address on your local network with your API key",
  }[route];
  return `${what} ${where}. ${CHECK[route]} ${allowCoversText("rewrite")}`;
}

export function cleanUpSendsText(host: string, route: SendRoute): string {
  return `Sends ${CLEAN_UP_SENDS} to ${destination(host, route)}.`;
}

export function dictationConsentText(host: string, sendsKey: boolean): string {
  const what = DICTATION_API_SENDS.charAt(0).toUpperCase() + DICTATION_API_SENDS.slice(1);
  return `${what} are sent to ${sendsKey ? destination(host, "hosted") : host}.`;
}

export const CHAT_MODEL_HELP = `${CHAT_SENDS} All of it goes to ${MODEL_CHOICE}.`;

export const REWRITE_MODEL_HELP = `Rewrite sends ${REWRITE_SENDS} to ${MODEL_CHOICE}.`;

export const DICTATION_APP_SENDS = `Through an API, it sends ${DICTATION_API_SENDS} to the service you choose, with your key when it takes one. Clean-up sends ${CLEAN_UP_SENDS} to the AI connection.`;
