import { createSignal, onCleanup } from "solid-js";
import { backend } from "./backend";
import type { AskingView, LetInView, ShownLink } from "./generated";
import { report } from "./state";

/** The link this client has open, and the device that asked on it. Both outlive the menu that shows them, which a click
 * elsewhere closes. */
const [link, setLink] = createSignal<ShownLink | null>(null);
const [asking, setAsking] = createSignal<AskingView | null>(null);
export { link, asking };

/** Shows a fresh link, and once a device asks on it and the two traded numbers, shows that device and calls `prompt` to
 * bring the menu up. */
export const linkDevice = (prompt: () => void) =>
  backend.accountLink().then((shown) => {
    setAsking(null);
    setLink(shown);
    backend.accountAsked().then((asked) => {
      if (link() !== shown) return;
      setLink(null);
      setAsking(asked);
      if (asked) prompt();
    }, report);
  }, report);

/** Stops showing the link, which stays open until it expires. */
export const hideLink = () => setLink(null);

export const answer = (approve: boolean) => {
  setAsking(null);
  return backend.accountAnswer(approve);
};

export const ASKS = (name: string) => `${name} asks to join. Let it in only if it shows the same number.`;

export const REMOVE_CONFIRM = (name: string) => `Remove ${name}? It loses every server of this account.`;

/** A client's way into another's account: it asks, shows the number while it waits for approval, then confirms.
 * Leaving the form before it joins turns the account down. `unjoined` runs once an ask ends without joining. */
export function joining(ask: (link: string) => Promise<string>, unjoined?: () => void) {
  const [number, setNumber] = createSignal<string | null>(null);
  const [letIn, setLetIn] = createSignal<LetInView | null>(null);
  let open = true;
  let joined = false;
  const turnDown = () => {
    unjoined?.();
    return backend.accountTurnDown().catch(report);
  };
  onCleanup(() => {
    open = false;
    if (letIn() && !joined) turnDown();
  });
  const start = async (link: string) => {
    try {
      setNumber(await ask(link));
      const view = await backend.accountAnswered();
      if (open) setLetIn(view);
      else await turnDown();
    } catch (error) {
      unjoined?.();
      throw error;
    } finally {
      setNumber(null);
    }
  };
  const join = async () => {
    joined = true;
    try {
      await backend.accountJoin();
    } catch (error) {
      unjoined?.();
      throw error;
    }
  };
  return { number, letIn, start, join };
}

/** What an account holds, in one line each: its devices, then its servers. */
export const holdings = (view: LetInView) => [
  `Devices: ${view.devices.join(", ")}`,
  `Servers: ${view.servers.length === 0 ? "none" : view.servers.join(", ")}`,
];
