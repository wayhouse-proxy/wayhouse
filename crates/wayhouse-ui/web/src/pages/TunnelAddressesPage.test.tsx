import { render as rtlRender, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "../api";

const api = vi.hoisted(() => ({
  getTunnelAddresses: vi.fn(),
  releaseTunnelAddress: vi.fn(),
  rotateOriginPsk: vi.fn(),
}));
vi.mock("../api", async (orig) => ({ ...(await orig<typeof import("../api")>()), ...api }));

import { TunnelAddressesPage } from "./TunnelAddressesPage";

const NOW = 1_800_000_000;
const render = (ui: React.ReactElement) => rtlRender(<MemoryRouter>{ui}</MemoryRouter>);

beforeEach(() => {
  vi.spyOn(Date, "now").mockReturnValue(NOW * 1000);
  api.rotateOriginPsk.mockReset().mockResolvedValue({ name: "fra-origin", active: "a", pending: "b" });
  api.releaseTunnelAddress.mockReset().mockResolvedValue({ revision: 5, released: "10.200.0.3" });
  api.getTunnelAddresses.mockReset().mockResolvedValue({
    network: "10.200.0.0/24",
    allocated: 2,
    capacity: 254,
    entries: [
      {
        role: "origin",
        name: "fra-origin",
        address: "10.200.0.2",
        first_seen: NOW - 86_400,
        last_seen: NOW - 120,
        stale: false,
        keyless: false,
      },
      {
        role: "proxy",
        name: "edge-1",
        address: "10.200.0.3",
        first_seen: NOW - 40 * 86_400,
        last_seen: NOW - 20 * 86_400,
        stale: true,
        keyless: false,
      },
    ],
  });
});

describe("TunnelAddressesPage", () => {
  it("shows the network, its usage and one row per owner", async () => {
    render(<TunnelAddressesPage />);
    expect(await screen.findByText("10.200.0.0/24")).toBeInTheDocument();
    expect(screen.getByText(/2 of 254 allocated/)).toBeInTheDocument();

    const origin = screen.getByText("fra-origin").closest("tr")!;
    expect(within(origin).getByText("origin")).toBeInTheDocument();
    expect(within(origin).getByText("10.200.0.2")).toBeInTheDocument();
    expect(within(origin).getByText("2 min ago")).toBeInTheDocument();
    expect(within(origin).getByText("active")).toBeInTheDocument();

    const proxy = screen.getByText("edge-1").closest("tr")!;
    expect(within(proxy).getByText("proxy")).toBeInTheDocument();
    expect(within(proxy).getByText("20 d ago")).toBeInTheDocument();
    expect(within(proxy).getByText("stale")).toBeInTheDocument();
  });

  it("marks an origin registered without a tunnel key", async () => {
    api.getTunnelAddresses.mockResolvedValue({
      network: null,
      allocated: 1,
      capacity: null,
      entries: [
        { role: "origin", name: "old-origin", address: "10.200.0.9", first_seen: NOW, last_seen: NOW, stale: false, keyless: true },
      ],
    });
    render(<TunnelAddressesPage />);
    const row = (await screen.findByText("old-origin")).closest("tr")!;
    expect(within(row).getByText("no tunnel key")).toBeInTheDocument();
    expect(within(row).queryByText("active")).not.toBeInTheDocument();
  });

  it("links an origin to a pre-filled new code, and a proxy not at all", async () => {
    render(<TunnelAddressesPage />);
    const link = await screen.findByRole("link", { name: "Re-enroll fra-origin" });
    expect(link).toHaveAttribute("href", "/nodes/add?role=agent&name=fra-origin");
    expect(screen.queryByRole("link", { name: "Re-enroll edge-1" })).not.toBeInTheDocument();
  });

  it("explains how to free a stale address when one is listed", async () => {
    render(<TunnelAddressesPage />);
    expect(await screen.findByText(/1 stale/)).toBeInTheDocument();
    expect(screen.getByText(/Nothing is freed automatically/)).toBeInTheDocument();
  });

  it("releases an address after a confirmation and reloads the table", async () => {
    render(<TunnelAddressesPage />);
    const row = (await screen.findByText("edge-1")).closest("tr")!;
    await userEvent.click(within(row).getByRole("button", { name: "Release edge-1" }));
    expect(api.releaseTunnelAddress).not.toHaveBeenCalled();

    await userEvent.click(screen.getByRole("button", { name: "Release address" }));
    expect(api.releaseTunnelAddress).toHaveBeenCalledWith("proxy", "edge-1");
    expect(await screen.findByText(/released 10\.200\.0\.3 from edge-1/)).toBeInTheDocument();
    expect(api.getTunnelAddresses).toHaveBeenCalledTimes(2);
  });

  it("releases nothing when the confirmation is cancelled", async () => {
    render(<TunnelAddressesPage />);
    const row = (await screen.findByText("fra-origin")).closest("tr")!;
    await userEvent.click(within(row).getByRole("button", { name: "Release fra-origin" }));
    await userEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(api.releaseTunnelAddress).not.toHaveBeenCalled();
  });

  it("uses the origin route for an origin and shows a failed release", async () => {
    api.releaseTunnelAddress.mockRejectedValue(new ApiError(404, "no such origin"));
    render(<TunnelAddressesPage />);
    const row = (await screen.findByText("fra-origin")).closest("tr")!;
    await userEvent.click(within(row).getByRole("button", { name: "Release fra-origin" }));
    await userEvent.click(screen.getByRole("button", { name: "Release address" }));
    expect(api.releaseTunnelAddress).toHaveBeenCalledWith("origin", "fra-origin");
    expect(await screen.findByText(/release fra-origin failed: no such origin/)).toBeInTheDocument();
  });

  it("rotates an origin's key after a confirmation, and offers no rotation for a proxy", async () => {
    render(<TunnelAddressesPage />);
    const row = (await screen.findByText("fra-origin")).closest("tr")!;
    await userEvent.click(within(row).getByRole("button", { name: "Rotate key fra-origin" }));
    expect(api.rotateOriginPsk).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole("button", { name: "Rotate key" }));
    expect(api.rotateOriginPsk).toHaveBeenCalledWith("fra-origin");
    expect(await screen.findByText(/key rotation started for fra-origin/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Rotate key edge-1" })).toBeNull();
  });

  it("shows a refused rotation", async () => {
    api.rotateOriginPsk.mockRejectedValue(new ApiError(409, "a rotation is already pending"));
    render(<TunnelAddressesPage />);
    const row = (await screen.findByText("fra-origin")).closest("tr")!;
    await userEvent.click(within(row).getByRole("button", { name: "Rotate key fra-origin" }));
    await userEvent.click(screen.getByRole("button", { name: "Rotate key" }));
    expect(await screen.findByText(/rotate fra-origin failed: a rotation is already pending/)).toBeInTheDocument();
  });

  it("says when the controller has no tunnel network", async () => {
    api.getTunnelAddresses.mockResolvedValue({
      network: null,
      allocated: 0,
      capacity: null,
      entries: [],
    });
    render(<TunnelAddressesPage />);
    expect(await screen.findByText(/no --tunnel-network/)).toBeInTheDocument();
    expect(screen.getByText("No tunnel addresses assigned yet.")).toBeInTheDocument();
  });

  it("shows the controller's error instead of a table", async () => {
    api.getTunnelAddresses.mockRejectedValue(
      new ApiError(503, "no controller configured (--controller-url)"),
    );
    render(<TunnelAddressesPage />);
    expect(await screen.findByText("no controller configured (--controller-url)")).toBeInTheDocument();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
  });

  it("refresh fetches the table again", async () => {
    render(<TunnelAddressesPage />);
    await screen.findByText("fra-origin");
    await userEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(api.getTunnelAddresses).toHaveBeenCalledTimes(2);
  });
});
