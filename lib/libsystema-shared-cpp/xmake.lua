-- Install the header-only SystemA C++26 wrapper from libsystema-shared-cpp.
-- The source tree is selected by the `systema-source-dir` option so the
-- checkout is never hard-coded.  The C ABI (shared library and generated
-- header) is provided by the `libsystema-shared` package.

package("libsystema-shared-cpp")
    set_kind("library", {headeronly = true})
    set_description("SystemA C++26 client bindings")
    set_license("MIT")

    add_configs("profile", {
        description = "Cargo profile used by the libsystema-shared-c dependency.",
        default = "release",
        values = {"debug", "release"}
    })

    -- The dependency is added in `on_load` so its Cargo profile follows this
    -- package's `profile` config instead of always using the dependency's
    -- default (release).
    on_load(function (package)
        package:add("deps", "libsystema-shared-c", {
            configs = {profile = package:config("profile")}
        })
    end)

    -- Reinstall on every require pass so header edits are never served from a
    -- stale package directory.
    set_policy("package.install_always", true)

    on_install(function (package)
        local repo_dir = get_config("systema-source-dir")
        if not repo_dir or repo_dir == "" then
            repo_dir = path.join(os.projectdir(), "..", "systema")
        end
        if not path.is_absolute(repo_dir) then
            repo_dir = path.join(os.projectdir(), repo_dir)
        end

        local cpp_dir = path.join(repo_dir, "lib", "libsystema-shared-cpp")
        local includedir = package:installdir("include")

        os.mkdir(includedir)
        os.cp(path.join(cpp_dir, "include", "sysa.hpp"), includedir)
        os.cp(path.join(cpp_dir, "include", "sysa"), path.join(includedir, "sysa"))
    end)

    on_test(function (package)
        assert(package:check_cxxsnippets({test = [[
            #include <sysa.hpp>
            void test() {
                auto admin = sysa::StagingAdmin::create("/tmp/sysa-package-test.sock");
                (void)admin;
            }
        ]]}, {configs = {languages = "c++26"}}))
    end)
package_end()
