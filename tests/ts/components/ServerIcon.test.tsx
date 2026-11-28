import { describe, it, expect } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import { ServerIcon, isImageIcon } from '../../../apps/desktop/src/components/ServerIcon';

describe('ServerIcon', () => {
  it('detects https, http, and data:image URLs as image icons', () => {
    expect(isImageIcon('https://example.com/logo.png')).toBe(true);
    expect(isImageIcon('http://localhost/logo.svg')).toBe(true);
    expect(isImageIcon('data:image/png;base64,iVBORw0KGgo=')).toBe(true);
    expect(isImageIcon('📦')).toBe(false);
    expect(isImageIcon(null)).toBe(false);
  });

  it('renders an image for uploaded data URLs and resets failure state when icon changes', () => {
    const { rerender } = render(<ServerIcon icon="https://broken.test/icon.png" />);
    const img = screen.getByTestId('server-icon-img');
    fireEvent.error(img);
    expect(screen.getByTestId('server-icon-fallback')).toBeInTheDocument();

    rerender(<ServerIcon icon="data:image/png;base64,iVBORw0KGgo=" />);
    const updatedImg = screen.getByTestId('server-icon-img');
    expect(updatedImg).toHaveAttribute('src', 'data:image/png;base64,iVBORw0KGgo=');
  });
});
