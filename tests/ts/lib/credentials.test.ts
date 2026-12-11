import { describe, it, expect, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import {
  findPriorCredential,
  fillEmptyCredentialValues,
  filterNonEmptyProfileValues,
  redactedKeys,
  REDACTED_SECRET,
  getPriorCredentialValues,
  listCredentialProfiles,
  getCredentialProfilesForServer,
  getCredentialProfile,
  createCredentialProfile,
  renameCredentialProfile,
  updateCredentialProfile,
  deleteCredentialProfile,
  type PriorCredentialSummary,
} from '../../../apps/desktop/src/lib/api/credentials';
import { saveServerInputs } from '../../../apps/desktop/src/lib/api/registry';

const mockedInvoke = vi.mocked(invoke);

describe('credentials API (Issue #227)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  describe('findPriorCredential', () => {
    it('returns PriorCredentialSummary when found', async () => {
      const mockSummary: PriorCredentialSummary = {
        source_space_id: 'space-work-123',
        source_space_name: 'Work',
        server_id: 'io.github.github/github-mcp-server',
        available_keys: ['GITHUB_PERSONAL_ACCESS_TOKEN'],
        updated_at: '2026-11-09T16:00:00Z',
      };

      mockedInvoke.mockResolvedValueOnce(mockSummary);

      const result = await findPriorCredential(
        'space-personal-456',
        'io.github.github/github-mcp-server',
        ['GITHUB_PERSONAL_ACCESS_TOKEN']
      );

      expect(mockedInvoke).toHaveBeenCalledWith('find_prior_credential', {
        spaceId: 'space-personal-456',
        serverId: 'io.github.github/github-mcp-server',
        inputIds: ['GITHUB_PERSONAL_ACCESS_TOKEN'],
      });
      expect(result).toEqual(mockSummary);
    });

    it('returns null when no prior credentials exist', async () => {
      mockedInvoke.mockResolvedValueOnce(null);

      const result = await findPriorCredential(
        'space-personal-456',
        'io.github.github/github-mcp-server'
      );

      expect(result).toBeNull();
    });
  });

  describe('getPriorCredentialValues', () => {
    it('fetches decrypted values for requested inputIds only', async () => {
      const mockValues = {
        GITHUB_PERSONAL_ACCESS_TOKEN: 'ghp_secret_token_123',
      };

      mockedInvoke.mockResolvedValueOnce(mockValues);

      const result = await getPriorCredentialValues(
        'space-work-123',
        'io.github.github/github-mcp-server',
        ['GITHUB_PERSONAL_ACCESS_TOKEN']
      );

      expect(mockedInvoke).toHaveBeenCalledWith('get_prior_credential_values', {
        sourceSpaceId: 'space-work-123',
        serverId: 'io.github.github/github-mcp-server',
        inputIds: ['GITHUB_PERSONAL_ACCESS_TOKEN'],
      });
      expect(result).toEqual(mockValues);
    });
  });

  describe('fillEmptyCredentialValues', () => {
    it('fills blank form fields without replacing values already entered by the user', () => {
      expect(
        fillEmptyCredentialValues(
          {
            GITHUB_PERSONAL_ACCESS_TOKEN: 'user-entered-token',
            GITHUB_API_URL: '',
          },
          {
            GITHUB_PERSONAL_ACCESS_TOKEN: 'prior-space-token',
            GITHUB_API_URL: 'https://api.github.com',
          },
          ['GITHUB_PERSONAL_ACCESS_TOKEN', 'GITHUB_API_URL']
        )
      ).toEqual({
        GITHUB_PERSONAL_ACCESS_TOKEN: 'user-entered-token',
        GITHUB_API_URL: 'https://api.github.com',
      });
    });

    it('treats whitespace-only fields as blank', () => {
      expect(
        fillEmptyCredentialValues({ TOKEN: '   ' }, { TOKEN: 'prior-space-token' }, ['TOKEN'])
      ).toEqual({
        TOKEN: 'prior-space-token',
      });
    });

    it('ignores undeclared keys such as OAuth tokens', () => {
      expect(
        fillEmptyCredentialValues(
          { TOKEN: '' },
          {
            TOKEN: 'prior-token',
            access_token: 'oauth-secret',
            refresh_token: 'oauth-refresh',
          },
          ['TOKEN']
        )
      ).toEqual({
        TOKEN: 'prior-token',
      });
    });
  });

  describe('redactedKeys', () => {
    it('finds masked values, including text typed onto the mask', () => {
      expect(
        redactedKeys({
          API_KEY: REDACTED_SECRET,
          TOKEN: `${REDACTED_SECRET}x`,
          URL: 'https://example.com',
        }).sort()
      ).toEqual(['API_KEY', 'TOKEN']);
      expect(redactedKeys({ URL: 'https://example.com' })).toEqual([]);
    });

    it('matches the daemon placeholder', () => {
      expect(REDACTED_SECRET).toBe('\u2022\u2022\u2022\u2022\u2022\u2022\u2022\u2022');
    });
  });

  describe('filterNonEmptyProfileValues', () => {
    it('strips empty and whitespace-only values and trims keys', () => {
      expect(
        filterNonEmptyProfileValues({
          ' API_KEY ': 'sk-live-123',
          OPTIONAL_EMPTY: '',
          OPTIONAL_SPACES: '   ',
          '   ': 'ignored',
          ORG: 'mcpmux',
        })
      ).toEqual({
        API_KEY: 'sk-live-123',
        ORG: 'mcpmux',
      });
    });
  });

  describe('central credential profile IPC wrappers', () => {
    it('invokes list, get-for-server, get, create, rename, update, and delete commands', async () => {
      mockedInvoke.mockResolvedValue([]);
      await listCredentialProfiles();
      expect(mockedInvoke).toHaveBeenCalledWith('list_credential_profiles');

      await getCredentialProfilesForServer('github');
      expect(mockedInvoke).toHaveBeenCalledWith('get_credential_profiles_for_server', {
        serverId: 'github',
      });

      await getCredentialProfile('prof-1');
      expect(mockedInvoke).toHaveBeenCalledWith('get_credential_profile', { id: 'prof-1' });

      await createCredentialProfile('Work', 'github', 'GitHub', { TOKEN: 'abc' });
      expect(mockedInvoke).toHaveBeenCalledWith('create_credential_profile', {
        name: 'Work',
        serverId: 'github',
        serverName: 'GitHub',
        values: { TOKEN: 'abc' },
      });

      await renameCredentialProfile('prof-1', 'Work Renamed');
      expect(mockedInvoke).toHaveBeenCalledWith('rename_credential_profile', {
        id: 'prof-1',
        name: 'Work Renamed',
      });

      await updateCredentialProfile('prof-1', 'Work', { TOKEN: 'rotated' });
      expect(mockedInvoke).toHaveBeenCalledWith('update_credential_profile', {
        id: 'prof-1',
        name: 'Work',
        values: { TOKEN: 'rotated' },
      });

      await deleteCredentialProfile('prof-1');
      expect(mockedInvoke).toHaveBeenCalledWith('delete_credential_profile', { id: 'prof-1' });
    });
  });

  describe('saveServerInputs tri-state credentialProfileId encoding', () => {
    it('omits credentialProfileId when undefined to preserve existing links', async () => {
      mockedInvoke.mockResolvedValueOnce(undefined);
      await saveServerInputs('srv', { ORG: 'acme' }, 'space-1');
      const [, payload] = mockedInvoke.mock.calls[0] as [string, Record<string, unknown>];
      expect('credentialProfileId' in payload).toBe(false);
    });

    it('sends empty string when null to explicitly unlink', async () => {
      mockedInvoke.mockResolvedValueOnce(undefined);
      await saveServerInputs('srv', {}, 'space-1', undefined, undefined, undefined, null);
      expect(mockedInvoke).toHaveBeenCalledWith(
        'save_server_inputs',
        expect.objectContaining({ credentialProfileId: '' })
      );
    });

    it('sends profile UUID when linking', async () => {
      mockedInvoke.mockResolvedValueOnce(undefined);
      await saveServerInputs('srv', {}, 'space-1', undefined, undefined, undefined, 'prof-123');
      expect(mockedInvoke).toHaveBeenCalledWith(
        'save_server_inputs',
        expect.objectContaining({ credentialProfileId: 'prof-123' })
      );
    });
  });
});
