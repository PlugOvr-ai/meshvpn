#!/usr/bin/env python3
"""Writes MeshVPN.xcodeproj/project.pbxproj: the app and its Packet Tunnel extension, with
folder-synchronized groups (every file in MeshVPN/ and PacketTunnel/ belongs to its target).
Run again after changing settings here; adding source files needs nothing."""
import hashlib, os

def uid(name):
    return hashlib.sha1(name.encode()).hexdigest()[:24].upper()

APP_ID = "ai.plugovr.meshvpn"
EXT_ID = APP_ID + ".PacketTunnel"
LIB = "$(PROJECT_DIR)/../mobile/target"

I = {k: uid(k) for k in """project maingroup products appref extref appgroup extgroup extexcept
apptarget exttarget appsources extsources appframeworks extframeworks appresources extresources
embed embedfile dep proxy projlist applist extlist projdebug projrelease appdebug apprelease
extdebug extrelease""".split()}

def settings(d):
    out = []
    for k, v in d.items():
        v = v if v.startswith('"') or v.startswith("(") else f'"{v}"'
        out.append(f"\t\t\t\t{k} = {v};")
    return "\n".join(out)

common = {
    "ALWAYS_SEARCH_USER_PATHS": "NO", "CLANG_ENABLE_MODULES": "YES", "SWIFT_VERSION": "5.0",
    "IPHONEOS_DEPLOYMENT_TARGET": "16.0", "SDKROOT": "iphoneos", "TARGETED_DEVICE_FAMILY": "1,2",
    "CODE_SIGN_STYLE": "Automatic", "MARKETING_VERSION": "0.1", "CURRENT_PROJECT_VERSION": "1",
}
def proj_cfg(debug):
    d = dict(common)
    d.update({"SWIFT_OPTIMIZATION_LEVEL": "-Onone" if debug else "-O",
              "ONLY_ACTIVE_ARCH": "YES" if debug else "NO", "ENABLE_TESTABILITY": "YES" if debug else "NO",
              "DEBUG_INFORMATION_FORMAT": "dwarf" if debug else "dwarf-with-dsym"})
    return d
app = {
    "PRODUCT_BUNDLE_IDENTIFIER": APP_ID, "PRODUCT_NAME": "meshvpn", "GENERATE_INFOPLIST_FILE": "YES",
    "INFOPLIST_KEY_CFBundleDisplayName": "meshvpn", "INFOPLIST_KEY_UILaunchScreen_Generation": "YES",
    "INFOPLIST_KEY_UISupportedInterfaceOrientations": "UIInterfaceOrientationPortrait",
    "CODE_SIGN_ENTITLEMENTS": "Entitlements/MeshVPN.entitlements",
    "LD_RUNPATH_SEARCH_PATHS": '"$(inherited) @executable_path/Frameworks"',
}
ext = {
    "PRODUCT_BUNDLE_IDENTIFIER": EXT_ID, "PRODUCT_NAME": "PacketTunnel", "INFOPLIST_FILE": "PacketTunnel/Info.plist", "GENERATE_INFOPLIST_FILE": "YES",
    "CODE_SIGN_ENTITLEMENTS": "Entitlements/PacketTunnel.entitlements", "SKIP_INSTALL": "YES",
    "SWIFT_OBJC_BRIDGING_HEADER": "PacketTunnel/Bridging.h",
    '"LIBRARY_SEARCH_PATHS[sdk=iphoneos*]"': f"{LIB}/aarch64-apple-ios/release",
    '"LIBRARY_SEARCH_PATHS[sdk=iphonesimulator*]"': f"{LIB}/aarch64-apple-ios-sim/release",
    "OTHER_LDFLAGS": '"-lmeshvpn_mobile -lresolv -framework Security -framework SystemConfiguration"',
    "LD_RUNPATH_SEARCH_PATHS": '"$(inherited) @executable_path/Frameworks @executable_path/../../Frameworks"',
}

def cfg(key, name, d):
    return f"""\t\t{I[key]} /* {name} */ = {{
\t\t\tisa = XCBuildConfiguration;
\t\t\tbuildSettings = {{
{settings(d)}
\t\t\t}};
\t\t\tname = {name};
\t\t}};"""

def cfglist(key, a, b, what):
    return f"""\t\t{I[key]} /* Build configuration list for {what} */ = {{
\t\t\tisa = XCConfigurationList;
\t\t\tbuildConfigurations = (
\t\t\t\t{I[a]} /* Debug */,
\t\t\t\t{I[b]} /* Release */,
\t\t\t);
\t\t\tdefaultConfigurationIsVisible = 0;
\t\t\tdefaultConfigurationName = Release;
\t\t}};"""

def phase(key, isa, files=""):
    return f"""\t\t{I[key]} = {{
\t\t\tisa = {isa};
\t\t\tbuildActionMask = 2147483647;
\t\t\tfiles = ({files}
\t\t\t);
\t\t\trunOnlyForDeploymentPostprocessing = 0;
\t\t}};"""

def target(key, name, product_type, phases, group, product, deps="", cfgl=""):
    return f"""\t\t{I[key]} /* {name} */ = {{
\t\t\tisa = PBXNativeTarget;
\t\t\tbuildConfigurationList = {I[cfgl]};
\t\t\tbuildPhases = (
{"".join(f"{chr(9)*4}{I[p]},{chr(10)}" for p in phases)}\t\t\t);
\t\t\tbuildRules = (
\t\t\t);
\t\t\tdependencies = ({deps}
\t\t\t);
\t\t\tfileSystemSynchronizedGroups = (
\t\t\t\t{I[group]},
\t\t\t);
\t\t\tname = {name};
\t\t\tproductName = {name};
\t\t\tproductReference = {I[product]};
\t\t\tproductType = "{product_type}";
\t\t}};"""

text = f"""// !$*UTF8*$!
{{
\tarchiveVersion = 1;
\tclasses = {{
\t}};
\tobjectVersion = 77;
\tobjects = {{

\t\t{I['embedfile']} = {{isa = PBXBuildFile; fileRef = {I['extref']}; settings = {{ATTRIBUTES = (RemoveHeadersOnCopy, ); }}; }};

\t\t{I['proxy']} = {{
\t\t\tisa = PBXContainerItemProxy;
\t\t\tcontainerPortal = {I['project']};
\t\t\tproxyType = 1;
\t\t\tremoteGlobalIDString = {I['exttarget']};
\t\t\tremoteInfo = PacketTunnel;
\t\t}};

\t\t{I['embed']} = {{
\t\t\tisa = PBXCopyFilesBuildPhase;
\t\t\tbuildActionMask = 2147483647;
\t\t\tdstPath = "";
\t\t\tdstSubfolderSpec = 13;
\t\t\tfiles = (
\t\t\t\t{I['embedfile']},
\t\t\t);
\t\t\tname = "Embed Foundation Extensions";
\t\t\trunOnlyForDeploymentPostprocessing = 0;
\t\t}};

\t\t{I['appref']} = {{isa = PBXFileReference; explicitFileType = wrapper.application; includeInIndex = 0; path = meshvpn.app; sourceTree = BUILT_PRODUCTS_DIR; }};
\t\t{I['extref']} = {{isa = PBXFileReference; explicitFileType = "wrapper.app-extension"; includeInIndex = 0; path = PacketTunnel.appex; sourceTree = BUILT_PRODUCTS_DIR; }};

\t\t{I['extexcept']} = {{
\t\t\tisa = PBXFileSystemSynchronizedBuildFileExceptionSet;
\t\t\tmembershipExceptions = (
\t\t\t\tInfo.plist,
\t\t\t\tBridging.h,
\t\t\t);
\t\t\ttarget = {I['exttarget']};
\t\t}};
\t\t{I['appgroup']} = {{isa = PBXFileSystemSynchronizedRootGroup; path = MeshVPN; sourceTree = "<group>"; }};
\t\t{I['extgroup']} = {{isa = PBXFileSystemSynchronizedRootGroup; exceptions = ({I['extexcept']}, ); path = PacketTunnel; sourceTree = "<group>"; }};

{phase('appframeworks', 'PBXFrameworksBuildPhase')}
{phase('extframeworks', 'PBXFrameworksBuildPhase')}
{phase('appsources', 'PBXSourcesBuildPhase')}
{phase('extsources', 'PBXSourcesBuildPhase')}
{phase('appresources', 'PBXResourcesBuildPhase')}
{phase('extresources', 'PBXResourcesBuildPhase')}

\t\t{I['maingroup']} = {{
\t\t\tisa = PBXGroup;
\t\t\tchildren = (
\t\t\t\t{I['appgroup']},
\t\t\t\t{I['extgroup']},
\t\t\t\t{I['products']},
\t\t\t);
\t\t\tsourceTree = "<group>";
\t\t}};
\t\t{I['products']} = {{
\t\t\tisa = PBXGroup;
\t\t\tchildren = (
\t\t\t\t{I['appref']},
\t\t\t\t{I['extref']},
\t\t\t);
\t\t\tname = Products;
\t\t\tsourceTree = "<group>";
\t\t}};

{target('apptarget', 'MeshVPN', 'com.apple.product-type.application', ['appsources', 'appframeworks', 'appresources', 'embed'], 'appgroup', 'appref', f"{chr(10)}{chr(9)*4}{I['dep']},", 'applist')}
{target('exttarget', 'PacketTunnel', 'com.apple.product-type.app-extension', ['extsources', 'extframeworks', 'extresources'], 'extgroup', 'extref', '', 'extlist')}

\t\t{I['project']} /* Project object */ = {{
\t\t\tisa = PBXProject;
\t\t\tattributes = {{
\t\t\t\tBuildIndependentTargetsInParallel = 1;
\t\t\t\tLastSwiftUpdateCheck = 2600;
\t\t\t\tLastUpgradeCheck = 2600;
\t\t\t}};
\t\t\tbuildConfigurationList = {I['projlist']};
\t\t\tdevelopmentRegion = en;
\t\t\thasScannedForEncodings = 0;
\t\t\tknownRegions = (
\t\t\t\ten,
\t\t\t\tBase,
\t\t\t);
\t\t\tmainGroup = {I['maingroup']};
\t\t\tminimizedProjectReferenceProxies = 1;
\t\t\tpreferredProjectObjectVersion = 77;
\t\t\tproductRefGroup = {I['products']};
\t\t\tprojectDirPath = "";
\t\t\tprojectRoot = "";
\t\t\ttargets = (
\t\t\t\t{I['apptarget']},
\t\t\t\t{I['exttarget']},
\t\t\t);
\t\t}};

\t\t{I['dep']} = {{
\t\t\tisa = PBXTargetDependency;
\t\t\ttarget = {I['exttarget']};
\t\t\ttargetProxy = {I['proxy']};
\t\t}};

{cfg('projdebug', 'Debug', proj_cfg(True))}
{cfg('projrelease', 'Release', proj_cfg(False))}
{cfg('appdebug', 'Debug', app)}
{cfg('apprelease', 'Release', app)}
{cfg('extdebug', 'Debug', ext)}
{cfg('extrelease', 'Release', ext)}

{cfglist('projlist', 'projdebug', 'projrelease', 'PBXProject "MeshVPN"')}
{cfglist('applist', 'appdebug', 'apprelease', 'PBXNativeTarget "MeshVPN"')}
{cfglist('extlist', 'extdebug', 'extrelease', 'PBXNativeTarget "PacketTunnel"')}
\t}};
\trootObject = {I['project']} /* Project object */;
}}
"""
here = os.path.dirname(os.path.abspath(__file__))
open(os.path.join(here, "MeshVPN.xcodeproj", "project.pbxproj"), "w").write(text)
print("wrote MeshVPN.xcodeproj/project.pbxproj")
