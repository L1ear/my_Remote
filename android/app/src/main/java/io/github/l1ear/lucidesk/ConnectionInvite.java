package io.github.l1ear.lucidesk;

import android.net.Uri;

import java.net.URI;
import java.util.List;
import java.util.regex.Pattern;

/**
 * Parses Lucidesk QR invites:
 * 1. lucidesk://connect?mode=lan&address=<ip:port>&code=<fp.token>
 * 2. lucidesk://connect?mode=assist&address=<https://...>&code=<8digits>
 * 3. lucidesk://mesh?name=<net>&secret=<sec>&peers=<csv>&port=<port>&assist=<optional_url>
 */
record ConnectionInvite(
    Kind kind,
    String address,
    String code,
    String meshName,
    String meshSecret,
    String meshPeers,
    int desktopPort,
    String assistUrl
) {
    enum Kind { LAN, ASSIST, MESH_SYNC }

    private static final Pattern LAN_ADDRESS = Pattern.compile("(?:[0-9]{1,3}\\.){3}[0-9]{1,3}:[0-9]{1,5}");
    private static final Pattern LAN_CODE = Pattern.compile("[0-9a-fA-F]{64}\\.[0-9a-fA-F]{32}");

    boolean relay() {
        return kind == Kind.ASSIST;
    }

    static ConnectionInvite parse(String value) {
        if (value == null || value.length() > 2048) throw invalid();
        Uri link = Uri.parse(value.trim());
        if (!link.isHierarchical() || !"lucidesk".equals(link.getScheme())
                || link.getFragment() != null) {
            throw invalid();
        }
        String authority = link.getEncodedAuthority();
        String path = link.getEncodedPath();
        if (path != null && !path.isEmpty()) throw invalid();

        if ("mesh".equals(authority)) {
            return parseMeshSync(link);
        }
        if (!"connect".equals(authority) || link.getQueryParameterNames().size() != 3) {
            throw invalid();
        }
        String mode = singleParam(link, "mode");
        String address = singleParam(link, "address");
        String code = singleParam(link, "code");
        return switch (mode) {
            case "lan" -> {
                if (!validLanAddress(address) || !LAN_CODE.matcher(code).matches()) throw invalid();
                yield new ConnectionInvite(Kind.LAN, address, code, "", "", "", 21180, "");
            }
            case "assist" -> {
                if (!validAssistUrl(address) || !code.matches("[0-9]{8}")) throw invalid();
                yield new ConnectionInvite(Kind.ASSIST, address, code, "", "", "", 21180, address);
            }
            default -> throw invalid();
        };
    }

    private static ConnectionInvite parseMeshSync(Uri link) {
        String name = singleParam(link, "name").trim();
        String secret = singleParam(link, "secret").trim();
        if (name.isEmpty() || secret.isEmpty() || name.length() > 128 || secret.length() > 256) {
            throw invalid();
        }
        String peers = optionalParam(link, "peers").trim();
        int port = 21180;
        String portRaw = optionalParam(link, "port").trim();
        if (!portRaw.isEmpty()) {
            try {
                port = Integer.parseInt(portRaw);
            } catch (NumberFormatException e) {
                throw invalid();
            }
            if (port <= 0 || port > 65535) throw invalid();
        }
        String assist = optionalParam(link, "assist").trim();
        if (!assist.isEmpty() && !validAssistUrl(assist)) {
            assist = "";
        }
        return new ConnectionInvite(Kind.MESH_SYNC, "", "", name, secret, peers, port, assist);
    }

    private static String singleParam(Uri link, String name) {
        List<String> values = link.getQueryParameters(name);
        if (values.size() != 1) throw invalid();
        return values.get(0);
    }

    private static String optionalParam(Uri link, String name) {
        List<String> values = link.getQueryParameters(name);
        if (values.isEmpty()) return "";
        if (values.size() > 1) throw invalid();
        return values.get(0);
    }

    static boolean validAssistUrl(String address) {
        try {
            URI server = URI.create(address);
            return ("https".equals(server.getScheme()) || "wss".equals(server.getScheme()))
                && server.getHost() != null
                && server.getUserInfo() == null
                && server.getRawQuery() == null
                && server.getRawFragment() == null
                && (server.getRawPath().isEmpty() || "/".equals(server.getRawPath()));
        } catch (IllegalArgumentException e) {
            return false;
        }
    }

    private static boolean validLanAddress(String address) {
        if (!LAN_ADDRESS.matcher(address).matches()) return false;
        String[] parts = address.split("[.:]");
        for (int index = 0; index < 4; index++) {
            String octet = parts[index];
            if ((octet.length() > 1 && octet.startsWith("0")) || Integer.parseInt(octet) > 255) {
                return false;
            }
        }
        int port = Integer.parseInt(parts[4]);
        return port > 0 && port <= 65535;
    }

    private static IllegalArgumentException invalid() {
        return new IllegalArgumentException("连接二维码无效");
    }
}
