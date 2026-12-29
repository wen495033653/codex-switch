import { useRef } from 'react';

export function useBackdropClose(onClose) {
  const startedOnBackdropRef = useRef(false);

  const onPointerDown = (event) => {
    const isPrimaryPointer = event.button === undefined || event.button === 0;
    startedOnBackdropRef.current = isPrimaryPointer && event.target === event.currentTarget;
  };

  const onPointerUp = (event) => {
    if (event.target !== event.currentTarget) {
      startedOnBackdropRef.current = false;
    }
  };

  const onPointerCancel = () => {
    startedOnBackdropRef.current = false;
  };

  const onClick = (event) => {
    const shouldClose = startedOnBackdropRef.current && event.target === event.currentTarget;
    startedOnBackdropRef.current = false;
    if (shouldClose && typeof onClose === 'function') {
      onClose();
    }
  };

  return {
    onPointerDown,
    onPointerUp,
    onPointerCancel,
    onClick
  };
}
