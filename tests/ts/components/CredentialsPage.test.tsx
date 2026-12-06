import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const {
  listCredentialProfilesMock,
  getCredentialProfileMock,
  createCredentialProfileMock,
  renameCredentialProfileMock,
  updateCredentialProfileMock,
  deleteCredentialProfileMock,
} = vi.hoisted(() => ({
  listCredentialProfilesMock: vi.fn(),
  getCredentialProfileMock: vi.fn(),
  createCredentialProfileMock: vi.fn(),
  renameCredentialProfileMock: vi.fn(),
  updateCredentialProfileMock: vi.fn(),
  deleteCredentialProfileMock: vi.fn(),
}));

vi.mock('@/lib/api/credentials', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api/credentials')>()),
  listCredentialProfiles: listCredentialProfilesMock,
  getCredentialProfile: getCredentialProfileMock,
  createCredentialProfile: createCredentialProfileMock,
  renameCredentialProfile: renameCredentialProfileMock,
  updateCredentialProfile: updateCredentialProfileMock,
  deleteCredentialProfile: deleteCredentialProfileMock,
}));

import { CredentialsPage } from '@/features/credentials/CredentialsPage';
import type { CredentialProfileSummary } from '@/lib/api/credentials';

const profileWork: CredentialProfileSummary = {
  id: 'prof-work',
  name: 'Work GitHub',
  server_id: 'github',
  server_name: 'GitHub',
  input_keys: ['GITHUB_TOKEN'],
  usage_count: 2,
  usages: [
    { space_id: 'sp-1', space_name: 'Engineering', server_id: 'github', enabled: true },
    { space_id: 'sp-2', space_name: 'Ops', server_id: 'github', enabled: false },
  ],
  created_at: '2026-11-10T00:00:00Z',
  updated_at: '2026-11-10T00:00:00Z',
};

const profilePersonal: CredentialProfileSummary = {
  id: 'prof-personal',
  name: 'Personal OpenAI',
  server_id: 'openai',
  server_name: 'OpenAI',
  input_keys: ['OPENAI_API_KEY'],
  usage_count: 0,
  usages: [],
  created_at: '2026-11-10T00:00:00Z',
  updated_at: '2026-11-10T00:00:00Z',
};

describe('CredentialsPage', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listCredentialProfilesMock.mockResolvedValue([profileWork, profilePersonal]);
  });

  it('keeps secrets locked on initial load and shows linked Spaces blast radius', async () => {
    render(<CredentialsPage />);

    await screen.findByTestId('profile-sidebar-item-prof-work');
    expect(screen.getByTestId('locked-secret-key-GITHUB_TOKEN')).toBeInTheDocument();
    expect(screen.getByTestId('profile-usage-sp-1')).toHaveTextContent('Engineering');
    expect(screen.getByTestId('profile-usage-sp-2')).toHaveTextContent('Ops');
    // Plaintext secrets must NOT be eagerly fetched on mount or selection
    expect(getCredentialProfileMock).not.toHaveBeenCalled();
  });

  it('unlocks on demand, includes unsubmitted draft key on Save, and clears unsaved state', async () => {
    getCredentialProfileMock.mockResolvedValueOnce({
      ...profileWork,
      values: { GITHUB_TOKEN: 'ghp_initial_123' },
    });
    updateCredentialProfileMock.mockResolvedValueOnce({
      ...profileWork,
      input_keys: ['EXTRA_KEY', 'GITHUB_TOKEN'],
    });

    const user = userEvent.setup();
    render(<CredentialsPage />);

    await user.click(await screen.findByTestId('unlock-profile-secrets-btn'));
    expect(getCredentialProfileMock).toHaveBeenCalledWith('prof-work');

    const tokenInput = await screen.findByTestId('secret-value-input-GITHUB_TOKEN');
    expect(tokenInput).toHaveValue('ghp_initial_123');
    expect(tokenInput).toHaveAttribute('autocomplete', 'off');

    // Type into "Add New Secret Key" without clicking "+ Add Key"
    await user.type(screen.getByTestId('new-secret-key-input'), 'EXTRA_KEY');
    await user.type(screen.getByTestId('new-secret-value-input'), 'extra-secret-val');

    await user.click(screen.getByTestId('save-profile-keys-btn'));

    await waitFor(() => {
      expect(updateCredentialProfileMock).toHaveBeenCalledWith('prof-work', 'Work GitHub', {
        GITHUB_TOKEN: 'ghp_initial_123',
        EXTRA_KEY: 'extra-secret-val',
      });
    });

    await waitFor(() => {
      expect(screen.queryByTestId('save-profile-keys-btn')).not.toBeInTheDocument();
    });
  });

  it('prompts before discarding unsaved changes when switching profiles', async () => {
    getCredentialProfileMock.mockResolvedValueOnce({
      ...profileWork,
      values: { GITHUB_TOKEN: 'ghp_initial_123' },
    });

    const user = userEvent.setup();
    render(<CredentialsPage />);

    await user.click(await screen.findByTestId('unlock-profile-secrets-btn'));
    const tokenInput = await screen.findByTestId('secret-value-input-GITHUB_TOKEN');
    await user.type(tokenInput, '_edited');

    await user.click(screen.getByTestId('profile-sidebar-item-prof-personal'));
    expect(await screen.findByText('Discard unsaved secret changes?')).toBeInTheDocument();

    // Cancel keeps current profile & edits
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(screen.getByTestId('secret-value-input-GITHUB_TOKEN')).toHaveValue(
      'ghp_initial_123_edited'
    );
  });

  it('uses renameCredentialProfile without touching secrets when renaming', async () => {
    renameCredentialProfileMock.mockResolvedValueOnce({
      ...profileWork,
      name: 'Work GitHub Renamed',
    });

    const user = userEvent.setup();
    render(<CredentialsPage />);

    await user.click(await screen.findByTestId('edit-profile-name-btn'));
    const input = await screen.findByTestId('rename-profile-name-input');
    await user.clear(input);
    await user.type(input, 'Work GitHub Renamed');
    await user.click(screen.getByTestId('rename-profile-save-btn'));

    await waitFor(() => {
      expect(renameCredentialProfileMock).toHaveBeenCalledWith('prof-work', 'Work GitHub Renamed');
    });
    expect(updateCredentialProfileMock).not.toHaveBeenCalled();
    expect(getCredentialProfileMock).not.toHaveBeenCalled();
  });

  it('lists affected Spaces in the delete confirmation dialog and deletes on confirm', async () => {
    deleteCredentialProfileMock.mockResolvedValueOnce(undefined);

    const user = userEvent.setup();
    render(<CredentialsPage />);

    await user.click(await screen.findByTestId('delete-profile-btn'));
    expect(
      await screen.findByText(/Linked servers in "Engineering", "Ops" will be disconnected/i)
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Delete Profile' }));
    await waitFor(() => {
      expect(deleteCredentialProfileMock).toHaveBeenCalledWith('prof-work');
    });
  });

  it('rejects duplicate secret keys in CreateProfileModal and toasts on success', async () => {
    createCredentialProfileMock.mockResolvedValueOnce({
      ...profilePersonal,
      id: 'prof-new',
      name: 'Staging Stripe',
      server_id: 'stripe',
    });

    const user = userEvent.setup();
    render(<CredentialsPage />);

    await user.click(await screen.findByTestId('create-credential-profile-btn'));
    await user.type(screen.getByTestId('create-profile-name-input'), 'Staging Stripe');
    await user.type(screen.getByTestId('create-profile-server-id-input'), 'stripe');

    await user.type(screen.getByTestId('create-profile-key-input-0'), 'API_KEY');
    await user.type(screen.getByTestId('create-profile-value-input-0'), 'val1');
    await user.click(screen.getByRole('button', { name: /Add Variable/i }));
    await user.type(screen.getByTestId('create-profile-key-input-1'), 'API_KEY');
    await user.type(screen.getByTestId('create-profile-value-input-1'), 'val2');

    await user.click(screen.getByTestId('create-profile-submit-btn'));
    expect(await screen.findByRole('alert')).toHaveTextContent(/Duplicate secret key "API_KEY"/i);
    expect(createCredentialProfileMock).not.toHaveBeenCalled();

    // Fix duplicate key and submit cleanly
    const secondKey = screen.getByTestId('create-profile-key-input-1');
    await user.clear(secondKey);
    await user.type(secondKey, 'WEBHOOK_SECRET');
    await user.click(screen.getByTestId('create-profile-submit-btn'));

    await waitFor(() => {
      expect(createCredentialProfileMock).toHaveBeenCalledWith(
        'Staging Stripe',
        'stripe',
        null,
        { API_KEY: 'val1', WEBHOOK_SECRET: 'val2' }
      );
    });
    expect(await screen.findByText('Profile Created')).toBeInTheDocument();
  });

  it('reports clipboard write failures instead of faking success', async () => {
    getCredentialProfileMock.mockResolvedValueOnce({
      ...profileWork,
      values: { GITHUB_TOKEN: 'ghp_secret' },
    });

    const user = userEvent.setup();
    vi.spyOn(navigator.clipboard, 'writeText').mockRejectedValueOnce(new Error('Clipboard denied'));
    render(<CredentialsPage />);

    await user.click(await screen.findByTestId('unlock-profile-secrets-btn'));
    await user.click(await screen.findByTestId('copy-secret-btn-GITHUB_TOKEN'));

    expect(await screen.findByText('Clipboard Error')).toBeInTheDocument();
  });
});
