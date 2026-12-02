import { ApiError, NO_ANSWER } from "../api";

const sentence = (text: string) => {
  const trimmed = text.trim().replace(/\.$/u, "");
  return `${trimmed.charAt(0).toUpperCase()}${trimmed.slice(1)}.`;
};

const wait = (seconds: number) => {
  if (seconds < 60) {
    return seconds === 1 ? "1 second" : `${seconds} seconds`;
  }
  const minutes = Math.ceil(seconds / 60);
  return minutes === 1 ? "1 minute" : `${minutes} minutes`;
};

/**
 * What to tell someone about a failed request. services words its errors for people, such as
 * "too many logins from your network; try again in a minute", so those show as sentences.
 */
export function errorMessage(error: unknown): string {
  if (error instanceof ApiError) {
    if (error.status === NO_ANSWER) {
      return "Could not reach the server. Check your connection and try again.";
    }
    if (error.detail) {
      let text = error.detail
        .split("; ")
        .map((part) => sentence(part))
        .join(" ");
      if (error.status === 429 && error.retryAfter !== null) {
        text = text.replace("Try again later.", `Try again in ${wait(error.retryAfter)}.`);
      }
      return text;
    }
    if (error.status === 429) {
      return "Too many requests. Try again in a minute.";
    }
    if (error.status >= 500) {
      return "The server had a problem. Try again.";
    }
    return `The request failed with status ${error.status}.`;
  }
  return error instanceof Error ? error.message : String(error);
}

export const isStatus = (error: unknown, status: number): error is ApiError =>
  error instanceof ApiError && error.status === status;
