import { useNavigate } from "@solidjs/router";

import { FormError, useAction } from "../auth/forms";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { signOut } from "./account";

import styles from "../account/account.module.css";

export interface SignOutDialogProps {
  open: boolean;
  onClose: () => void;
  onSignedOut: () => void;
}

/** Confirmation dialog shared by every normal Sign out control. */
export function SignOutDialog(props: SignOutDialogProps) {
  const navigate = useNavigate();
  const out = useAction(async () => {
    await signOut();
    props.onClose();
    navigate("/app/login", { replace: true });
    props.onSignedOut();
  });

  return (
    <Dialog open={props.open} onClose={props.onClose} title="Sign out?">
      <FormError error={out.error()} />
      <div class={styles.actions}>
        <Button variant="danger" aria-disabled={aria(out.busy())} onClick={() => void out.start()}>
          Sign out
        </Button>
        <Button onClick={() => props.onClose()} data-autofocus>
          Cancel
        </Button>
      </div>
    </Dialog>
  );
}
