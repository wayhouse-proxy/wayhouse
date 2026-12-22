import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import { Login } from "./Login";

function status(body: unknown) {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response(JSON.stringify(body), { status: 200 })),
  );
}

afterEach(() => vi.unstubAllGlobals());

describe("Login", () => {
  it("shows only the password form when SSO is off", async () => {
    status({ enabled: false, local: true });
    render(<Login onLoggedIn={() => {}} />);
    expect(await screen.findByLabelText("Password")).toBeTruthy();
    expect(screen.queryByText("Sign in with SSO")).toBeNull();
  });

  it("offers SSO next to the password form and returns to this page", async () => {
    status({ enabled: true, local: true });
    render(<Login onLoggedIn={() => {}} />);
    const link = await screen.findByText("Sign in with SSO");
    expect(link.getAttribute("href")).toMatch(/^\/ui\/oidc\/login\?return_to=%2F/);
    expect(screen.getByLabelText("Password")).toBeTruthy();
  });

  it("hides the password form when SSO is the only login", async () => {
    status({ enabled: true, local: false });
    render(<Login onLoggedIn={() => {}} />);
    await screen.findByText("Sign in with SSO");
    await waitFor(() => expect(screen.queryByLabelText("Password")).toBeNull());
  });

  it("falls back to the password form when the status cannot be read", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("no", { status: 500 })));
    render(<Login onLoggedIn={() => {}} />);
    expect(await screen.findByLabelText("Password")).toBeTruthy();
  });
});
