import { useNavigate } from "@solidjs/router";

import { useAction } from "../auth/forms";
import { ConfirmDialog } from "../ui/ConfirmDialog";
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
    <ConfirmDialog
      open={props.open}
      onClose={props.onClose}
      title="Sign out?"
      confirmLabel="Sign out"
      busy={out.busy()}
      error={out.error()}
      focusCancel
      actionsClass={styles.actions}
      onConfirm={() => void out.start()}
    />
  );
}
