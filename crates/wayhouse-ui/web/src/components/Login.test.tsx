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
        status({ enabled: false, local: true, providers: [] });
        render(<Login onLoggedIn={() => {}} />);
        expect(await screen.findByLabelText("Password")).toBeTruthy();
        expect(screen.queryByText("Sign in with SSO")).toBeNull();
    });

    it("offers SSO next to the password form and returns to this page", async () => {
        status({
            enabled: true,
            local: true,
            providers: [{ name: "", label: "SSO", login: "/ui/oidc/login" }],
        });
        render(<Login onLoggedIn={() => {}} />);
        const link = await screen.findByText("Sign in with SSO");
        expect(link.getAttribute("href")).toMatch(/^\/ui\/oidc\/login\?return_to=%2F/);
        expect(screen.getByLabelText("Password")).toBeTruthy();
    });

    it("hides the password form when SSO is the only login", async () => {
        status({
            enabled: true,
            local: false,
            providers: [{ name: "", label: "SSO", login: "/ui/oidc/login" }],
        });
        render(<Login onLoggedIn={() => {}} />);
        await screen.findByText("Sign in with SSO");
        await waitFor(() => expect(screen.queryByLabelText("Password")).toBeNull());
    });

    it("offers one button per provider and only links to this console", async () => {
        status({
            enabled: true,
            local: true,
            providers: [
                { name: "corp", label: "corp", login: "/ui/oidc/corp/login" },
                { name: "partner", label: "partner", login: "/ui/oidc/partner/login" },
                { name: "evil", label: "evil", login: "https://evil.example/login" },
                { name: "evil2", label: "evil2", login: "//evil.example/ui/oidc/x" },
            ],
        });
        render(<Login onLoggedIn={() => {}} />);
        const corp = await screen.findByText("Sign in with corp");
        expect(corp.getAttribute("href")).toMatch(/^\/ui\/oidc\/corp\/login\?return_to=%2F/);
        expect(screen.getByText("Sign in with partner").getAttribute("href")).toMatch(
            /^\/ui\/oidc\/partner\/login\?/,
        );
        expect(screen.queryByText("Sign in with evil")).toBeNull();
        expect(screen.queryByText("Sign in with evil2")).toBeNull();
    });

    it("falls back to the password form when the status cannot be read", async () => {
        vi.stubGlobal(
            "fetch",
            vi.fn(async () => new Response("no", { status: 500 })),
        );
        render(<Login onLoggedIn={() => {}} />);
        expect(await screen.findByLabelText("Password")).toBeTruthy();
    });
});
