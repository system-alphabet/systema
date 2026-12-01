-- Build and install the SystemA C ABI from the `libsystema-shared-c` crate.
-- The crate is a cargo `cdylib`/`staticlib` that also generates its C header
-- through cbindgen, so the package only has to invoke cargo and lay the
-- artefacts out in the standard `include/` + `lib/` install layout.

package("libsystema-shared-c")
    set_description("SystemA C ABI (shared library and generated header)")
    set_license("MIT OR Apache-2.0")

    add_configs("profile", {
        description = "Cargo profile used to build the library.",
        default = "release",
        values = {"debug", "release"}
    })

    -- Reinstall on every require pass so Rust edits are never served from a
    -- stale package directory (cargo itself stays incremental).
    set_policy("package.install_always", true)

    on_install(function (package)
        local repo_dir = get_config("systema-source-dir")
        if not repo_dir or repo_dir == "" then
            repo_dir = path.join(os.projectdir(), "..", "systema")
        end
        if not path.is_absolute(repo_dir) then
            repo_dir = path.join(os.projectdir(), repo_dir)
        end

        local crate_dir = path.join(repo_dir, "lib", "libsystema-shared-c")
        local profile = package:config("profile")
        local target_dir = path.join(os.projectdir(), "build", "cargo")
        local outdir = path.join(target_dir, profile)

        local cargo = os.getenv("CARGO") or "cargo"
        local argv = {"build", "--manifest-path", path.join(crate_dir, "Cargo.toml")}
        if profile == "release" then
            table.insert(argv, "--release")
        end
        os.vrunv(cargo, argv, {envs = {CARGO_TARGET_DIR = target_dir}, curdir = crate_dir})

        local includedir = package:installdir("include")
        local libdir = package:installdir("lib")
        os.mkdir(includedir)
        os.mkdir(libdir)

        -- cbindgen writes the header next to the crate sources during the build.
        os.cp(path.join(crate_dir, "include", "systema_shared.h"), includedir)

        -- Ship the shared library (consumers deploy it beside the executable)
        -- and the static library (for fully static links).
        if package:is_plat("windows") then
            os.mkdir(package:installdir("bin"))
            os.cp(path.join(outdir, "systema_shared_c.dll"), package:installdir("bin"))
            for _, libfile in ipairs(os.files(path.join(outdir, "systema_shared_c*.lib"))) do
                os.cp(libfile, libdir)
            end
        elseif package:is_plat("macosx") then
            os.cp(path.join(outdir, "libsystema_shared_c.dylib"), libdir)
            os.cp(path.join(outdir, "libsystema_shared_c.a"), libdir)
        else
            os.cp(path.join(outdir, "libsystema_shared_c.so"), libdir)
            os.cp(path.join(outdir, "libsystema_shared_c.a"), libdir)
        end
    end)

    on_test(function (package)
        assert(package:has_cfuncs("sysa_version", {includes = "systema_shared.h"}))
    end)
package_end()
