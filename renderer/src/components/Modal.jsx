import { useId } from 'react';
import { useBackdropClose } from '../hooks/useBackdropClose';

export default function Modal({ title, onClose, children, width = '440px' }) {
    const titleId = useId();
    const backdropHandlers = useBackdropClose(onClose);
    const widthClass = width === '760px'
        ? 'modal-content-xxl'
        : (width === '560px' ? 'modal-content-xl' : 'modal-content-md');

    return (
        <div className="modal-overlay" {...backdropHandlers}>
            <div className={`modal-content ${widthClass}`} role="dialog" aria-modal="true" aria-labelledby={titleId}>
                <h3 className="modal-title" id={titleId}>{title}</h3>
                {children}
            </div>
        </div>
    );
}
