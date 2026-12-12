{
  description = "Nix-consumable compose stack for job-applier";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      lib = pkgs.lib;

      src = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./compose.yaml
          ./compose.dev.yaml
          ./deploy/Caddyfile
          ./deploy/images.lock.json
        ];
      };

      lockData = builtins.fromJSON (builtins.readFile "${src}/deploy/images.lock.json");
      fakeDigest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

      isUnpublished = entry:
        !(entry ? digest)
        || entry.digest == null
        || entry.digest == ""
        || entry.digest == "UNPUBLISHED";
      isValidDigest = digest:
        builtins.isString digest
        && builtins.match "^sha256:[0-9a-f]{64}$" digest != null
        && digest != fakeDigest;
      isValidImageRef = ref:
        if !builtins.isString ref then false else
        let parts = lib.splitString "@" ref;
        in builtins.length parts == 2
          && builtins.elemAt parts 0 != ""
          && isValidDigest (builtins.elemAt parts 1);
      hasInvalidDigest = entry:
        !isUnpublished entry && !(entry ? digest && isValidDigest entry.digest);
      invalidDigestServices = builtins.filter (
        name: hasInvalidDigest lockData.${name}
      ) (builtins.attrNames lockData);

      unpublishedServices =
        builtins.filter (name: isUnpublished lockData.${name}) (builtins.attrNames lockData);
      invalidDigestError =
        "deploy/images.lock.json contains invalid sha256 digest(s) for: ${lib.concatStringsSep ", " invalidDigestServices}";

      mkComposeStack = lib.makeOverridable (
        { allowUnpublished ? false }:
        if invalidDigestServices != [ ] then
          throw invalidDigestError
        else if unpublishedServices != [ ] && !allowUnpublished then
          pkgs.runCommand "job-applier-compose-stack-unpublished" { } ''
            echo "ERROR: deploy/images.lock.json contains UNPUBLISHED or missing digest(s) for: ${lib.concatStringsSep ", " unpublishedServices}" >&2
            echo "Update deploy/images.lock.json with published sha256 digests, or build .#compose-stack-fixture (allowUnpublished = true)." >&2
            exit 1
          ''
        else
          let
            imagesAttr = lib.mapAttrs (
              _name: entry:
              let
                digest = if isUnpublished entry then fakeDigest else entry.digest;
              in
              "${entry.repo}@${digest}"
            ) lockData;
            imagesJson = builtins.toJSON imagesAttr;
          in
          pkgs.runCommand "job-applier-compose-stack"
            {
              inherit src imagesJson;
              passAsFile = [ "imagesJson" ];
              nativeBuildInputs = [ pkgs.jq ];
            }
            ''
              mkdir -p "$out/deploy"
              cp "$src/compose.yaml" "$out/compose.yaml"
              cp "$src/compose.dev.yaml" "$out/compose.dev.yaml"
              cp "$src/deploy/Caddyfile" "$out/deploy/Caddyfile"
              jq . "$imagesJsonPath" > "$out/images.json"
            ''
      );

      envNames = {
        app = "JOB_APPLIER_IMAGE";
        gateway = "GATEWAY_IMAGE";
        ntfy = "NTFY_IMAGE";
        cloudflared = "CLOUDFLARED_IMAGE";
      };
      # Pure env-var-name -> repo@sha256 attrset (no IFD); throws on UNPUBLISHED unless allowUnpublished.
      mkImages = { allowUnpublished ? false }:
        if invalidDigestServices != [ ] then
          throw invalidDigestError
        else if unpublishedServices != [ ] && !allowUnpublished then
          throw "deploy/images.lock.json has UNPUBLISHED or missing digest(s) for: ${lib.concatStringsSep ", " unpublishedServices}"
        else
          lib.mapAttrs' (name: entry: {
            name = envNames.${name};
            value = "${entry.repo}@${if isUnpublished entry then fakeDigest else entry.digest}";
          }) lockData;

      composeStack = mkComposeStack { };
      composeStackFixture = composeStack.override { allowUnpublished = true; };
    in
    {
      lib.${system} = {
        compose-stack-images = mkImages { };
        compose-stack-images-fixture = mkImages { allowUnpublished = true; };
      };

      packages.${system} = {
        compose-stack = composeStack;
        compose-stack-fixture = composeStackFixture;
        default = composeStack;
      };

      checks.${system} = {
        compose-stack-digest-validation =
        let
          validDigest = "sha256:${lib.concatStrings (builtins.genList (_: "a") 64)}";
          invalidDigest = "sha256:${lib.concatStrings (builtins.genList (_: "g") 64)}";
          testCases = [
            { value = validDigest; expected = true; }
            { value = "sha256:${lib.concatStrings (builtins.genList (_: "a") 63)}"; expected = false; }
            { value = invalidDigest; expected = false; }
            { value = fakeDigest; expected = false; }
            { value = "SHA256:${lib.concatStrings (builtins.genList (_: "a") 64)}"; expected = false; }
            { value = "sha256:unpublished"; expected = false; }
            { value = null; expected = false; }
            { value = 42; expected = false; }
          ];
          entryCases = [
            { value = { digest = validDigest; }; expected = false; }
            { value = { digest = invalidDigest; }; expected = true; }
            { value = { digest = fakeDigest; }; expected = true; }
            { value = { }; expected = false; }
            { value = { digest = "UNPUBLISHED"; }; expected = false; }
            { value = { digest = null; }; expected = false; }
          ];
        in
        assert builtins.all (case: isValidDigest case.value == case.expected) testCases;
        assert builtins.all (case: hasInvalidDigest case.value == case.expected) entryCases;
        assert invalidDigestServices == [ ];
        assert builtins.all isValidImageRef (builtins.attrValues (mkImages { }));
          pkgs.runCommand "check-job-applier-compose-stack-digests" { } "touch $out";

        compose-stack =
        let
          python = pkgs.python3.withPackages (ps: [ ps.pyyaml ]);
          expectedImagesJson = builtins.toJSON (lib.mapAttrs (
            _name: entry:
            "${entry.repo}@${if isUnpublished entry then fakeDigest else entry.digest}"
          ) lockData);
        in
        pkgs.runCommand "check-job-applier-compose-stack"
          {
            inherit expectedImagesJson;
            nativeBuildInputs = [ python ];
            passAsFile = [ "expectedImagesJson" ];
          }
          ''
            python3 - <<'PY'
            import json
            import os
            import pathlib
            import re
            import yaml

            stack = pathlib.Path("${composeStackFixture}")

            class ComposeLoader(yaml.SafeLoader):
                pass

            def _construct_override(loader, node):
                if isinstance(node, yaml.SequenceNode):
                    return loader.construct_sequence(node)
                if isinstance(node, yaml.MappingNode):
                    return loader.construct_mapping(node)
                return loader.construct_scalar(node)

            ComposeLoader.add_constructor("!override", _construct_override)

            loopback_env_re = re.compile(r"^\$\{[A-Za-z0-9_]+:-127\.0\.0\.1\}$")
            loopback_short_re = re.compile(r"^(?:127\.0\.0\.1|\$\{[A-Za-z0-9_]+:-127\.0\.0\.1\}):")

            for filename in ("compose.yaml", "compose.dev.yaml"):
                path = stack / filename
                assert path.is_file(), f"Missing {path}"
                data = yaml.load(path.read_text(encoding="utf-8"), Loader=ComposeLoader)
                assert isinstance(data, dict) and "services" in data, f"{filename} missing services"
                for svc_name, svc in data["services"].items():
                    for port in svc.get("ports") or []:
                        if isinstance(port, str):
                            assert loopback_short_re.match(port), (
                                f"{filename}: service {svc_name} has non-loopback port bind: {port!r}"
                            )
                        elif isinstance(port, dict):
                            host_ip = str(port.get("host_ip", ""))
                            assert host_ip == "127.0.0.1" or loopback_env_re.match(host_ip), (
                                f"{filename}: service {svc_name} has non-loopback port bind: {port!r}"
                            )
                        else:
                            raise AssertionError(
                                f"{filename}: unexpected port entry in {svc_name}: {port!r}"
                            )

            caddyfile = stack / "deploy" / "Caddyfile"
            assert caddyfile.is_file() and caddyfile.stat().st_size > 0, (
                "Missing or empty deploy/Caddyfile"
            )

            images_path = stack / "images.json"
            assert images_path.is_file(), "Missing images.json"
            images = json.loads(images_path.read_text(encoding="utf-8"))
            expected_images = json.loads(pathlib.Path(os.environ["expectedImagesJsonPath"]).read_text(encoding="utf-8"))
            assert images == expected_images, "images.json differs from the real flake image output"
            expected_keys = {"app", "gateway", "ntfy", "cloudflared"}
            assert set(images.keys()) == expected_keys, (
                f"images.json keys mismatch: got {sorted(images.keys())}, expected {sorted(expected_keys)}"
            )
            digest_re = re.compile(r"^[^@\s]+@sha256:[0-9a-f]{64}$")
            for key, ref in images.items():
                assert isinstance(ref, str) and digest_re.match(ref), (
                    f"images.json[{key!r}] invalid pinned ref: {ref!r}"
                )

            print("compose-stack check passed")
            PY
            touch "$out"
          '';
      };
    };
}
