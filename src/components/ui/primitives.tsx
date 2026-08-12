/** Small shared building blocks. Everything visual comes from tokens. */

import * as Dialog from "@radix-ui/react-dialog";
import type { LucideIcon } from "lucide-react";
import type { ButtonHTMLAttributes, ReactNode } from "react";
import "./primitives.css";

export function Icon({
  as: Component,
  size = 16,
}: {
  as: LucideIcon;
  size?: number;
}) {
  return <Component size={size} strokeWidth={1.75} absoluteStrokeWidth />;
}

type ButtonVariant = "filled" | "outline" | "ghost" | "danger";

interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  icon?: LucideIcon;
  children?: ReactNode;
}

export function Button({
  variant = "ghost",
  icon,
  children,
  className = "",
  ...rest
}: ButtonProps) {
  return (
    <button className={`ec-btn ec-btn--${variant} ${className}`} {...rest}>
      {icon ? <Icon as={icon} /> : null}
      {children}
    </button>
  );
}

export function IconButton({
  icon,
  label,
  className = "",
  iconSize = 16,
  ...rest
}: {
  icon: LucideIcon;
  label: string;
  iconSize?: number;
} & ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <button
      className={`ec-icon-btn ${className}`}
      aria-label={label}
      title={label}
      {...rest}
    >
      <Icon as={icon} size={iconSize} />
    </button>
  );
}

export function Chip({
  icon,
  children,
  ...rest
}: {
  icon?: LucideIcon;
  children: ReactNode;
} & ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <button className="ec-chip" {...rest}>
      {icon ? <Icon as={icon} size={14} /> : null}
      <span>{children}</span>
    </button>
  );
}

export function Field({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: ReactNode;
}) {
  return (
    <label className="ec-field">
      <span className="ec-field__label">{label}</span>
      {children}
      {hint ? <span className="ec-field__hint">{hint}</span> : null}
    </label>
  );
}

export function SegmentedControl<T extends string>({
  value,
  options,
  onChange,
}: {
  value: T;
  options: { value: T; label: string }[];
  onChange: (value: T) => void;
}) {
  return (
    <div className="ec-segmented" role="group">
      {options.map((option) => (
        <button
          key={option.value}
          className={`ec-segmented__item${value === option.value ? " is-active" : ""}`}
          aria-pressed={value === option.value}
          onClick={() => onChange(option.value)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

/**
 * A modal yes/no for actions that destroy something the app cannot get
 * back. Focus lands on Cancel (first focusable), and Escape or a click
 * outside also cancels — destruction only happens by explicit choice.
 */
export function ConfirmDialog({
  open,
  title,
  body,
  confirmLabel,
  onCancel,
  onConfirm,
}: {
  open: boolean;
  title: string;
  body: string;
  confirmLabel: string;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  return (
    <Dialog.Root
      open={open}
      onOpenChange={(next) => {
        if (!next) onCancel();
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ec-dialog__overlay" />
        <Dialog.Content className="ec-dialog">
          <Dialog.Title className="ec-dialog__title">{title}</Dialog.Title>
          <Dialog.Description className="ec-dialog__body">
            {body}
          </Dialog.Description>
          <div className="ec-dialog__actions">
            <Button variant="outline" onClick={onCancel}>
              Cancel
            </Button>
            <Button variant="danger" onClick={onConfirm}>
              {confirmLabel}
            </Button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}

export function EmptyState({
  title,
  children,
}: {
  title: string;
  children?: ReactNode;
}) {
  return (
    <div className="ec-empty">
      <p className="ec-empty__title">{title}</p>
      {children ? <div className="ec-empty__body">{children}</div> : null}
    </div>
  );
}
