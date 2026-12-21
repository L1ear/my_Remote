package io.github.l1ear.lucidesk;

import android.net.Uri;

import java.net.URI;
import java.util.List;
import java.util.regex.Pattern;

record ConnectionInvite(boolean relay, boolean extendedDisplay, String address, String code) {
    private static final Pattern LAN_ADDRESS = Pattern.compile("(?:[0-9]{1,3}\\.){3}[0-9]{1,3}:[0-9]{1,5}");
    private static final Pattern LAN_CODE = Pattern.compile("[0-9a-fA-F]{64}\\.[0-9a-fA-F]{32}");

    static ConnectionInvite parse(String value) {
        if (value.length() > 2048) throw invalid();
        Uri link = Uri.parse(value);
        if (!link.isHierarchical() || !"lucidesk".equals(link.getScheme())
                || !"connect".equals(link.getEncodedAuthority()) || !"".equals(link.getEncodedPath())
                || link.getFragment() != null
                || link.getQueryParameterNames().size() != 3) {
            throw invalid();
        }
        String mode = parameter(link, "mode");
        String address = parameter(link, "address");
        String code = parameter(link, "code");
        return switch (mode) {
            case "lan" -> {
                if (!validLanAddress(address) || !LAN_CODE.matcher(code).matches()) throw invalid();
                yield new ConnectionInvite(false, false, address, code);
            }
            case "ext_display" -> {
                if (!validLanAddress(address) || !LAN_CODE.matcher(code).matches()) throw invalid();
                yield new ConnectionInvite(false, true, address, code);
            }
            case "assist" -> {
                URI server = URI.create(address);
                if (!("https".equals(server.getScheme()) || "wss".equals(server.getScheme()))
                        || server.getHost() == null || server.getUserInfo() != null
                        || server.getRawQuery() != null || server.getRawFragment() != null
                        || !(server.getRawPath().isEmpty() || "/".equals(server.getRawPath()))
                        || !code.matches("[0-9]{8}")) {
                    throw invalid();
                }
                yield new ConnectionInvite(true, false, address, code);
            }
            default -> throw invalid();
        };
    }

    private static String parameter(Uri link, String name) {
        List<String> values = link.getQueryParameters(name);
        if (values.size() != 1) throw invalid();
        return values.get(0);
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
