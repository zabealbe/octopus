import { createSignal, For, Match, Switch } from "solid-js";
import { backend } from "./backend";
import { Actions, TextField } from "./Dialog";
import { holdings, joining } from "./linking";
import { report, showModal } from "./state";

const close = () => showModal(null);

function SendText(props: {
  label: string;
  placeholder: string;
  submit: string;
  text: string;
  change: (text: string) => void;
  send: (text: string) => void;
}) {
  const complete = () => props.text.trim() !== "";
  const send = (event: SubmitEvent) => {
    event.preventDefault();
    if (complete()) props.send(props.text.trim());
  };
  return (
    <form class="pane dialog" onSubmit={send}>
      <TextField label={props.label} placeholder={props.placeholder} focus value={props.text} change={props.change} />
      <Actions submit={props.submit} complete={complete()} />
    </form>
  );
}

export function PairServer() {
  const [invite, setInvite] = createSignal("");
  return (
    <SendText
      label="invite"
      placeholder="from octopus pairing offer"
      submit="Pair"
      text={invite()}
      change={setInvite}
      send={(text) => backend.serverPair(text).then(close, report)}
    />
  );
}

/** Takes a link, shows the number to compare while the other device decides, then what this client is about to join. A
 * link that gets no answer is still there to send again. */
export function JoinAccount() {
  const { number, letIn, start, join } = joining(backend.accountAsk);
  const [link, setLink] = createSignal("");
  const confirm = (event: SubmitEvent) => {
    event.preventDefault();
    join().then(close, report);
  };
  return (
    <Switch>
      <Match when={letIn()}>
        {(view) => (
          <form class="pane dialog" onSubmit={confirm}>
            <div class="gh">account {view().id}</div>
            <For each={holdings(view())}>{(line) => <div class="fact">{line}</div>}</For>
            <Actions submit="Join" complete />
          </form>
        )}
      </Match>
      <Match when={number()}>
        {(shown) => (
          <div class="pane dialog">
            <div class="code">
              <div class="digits">{shown()}</div>
              <div class="exp">Approve this client on the device that made the link, if it shows this number.</div>
            </div>
          </div>
        )}
      </Match>
      <Match when={true}>
        <SendText
          label="link"
          placeholder="from Link a device… on another device"
          submit="Ask to join"
          text={link()}
          change={setLink}
          send={(text) => start(text).catch(report)}
        />
      </Match>
    </Switch>
  );
}
