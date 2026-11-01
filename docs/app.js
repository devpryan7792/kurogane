/**
 * KUROGANE OS (黒鉄) — Interactive Web Portal Engine
 * Implements Spatial-Craft (2D HUD + 2.5D + 3D WebGL Cartridge Assembly)
 * Zero-dependency modern ES6 + Three.js (via CDN with graceful fallback)
 */

// ============================================================================
// 1. SOUND SYNTHESIZER (Web Audio API - Zero External Assets)
// ============================================================================
class SoundEffects {
  constructor() {
    this.ctx = null;
    this.muted = false;
  }

  init() {
    if (!this.ctx && (window.AudioContext || window.webkitAudioContext)) {
      const AudioCtx = window.AudioContext || window.webkitAudioContext;
      this.ctx = new AudioCtx();
    }
  }

  toggleMute() {
    this.muted = !this.muted;
    return this.muted;
  }

  playClick() {
    if (this.muted) return;
    try {
      this.init();
      if (!this.ctx) return;
      const osc = this.ctx.createOscillator();
      const gain = this.ctx.createGain();
      osc.type = 'sine';
      osc.frequency.setValueAtTime(1200, this.ctx.currentTime);
      osc.frequency.exponentialRampToValueAtTime(400, this.ctx.currentTime + 0.04);
      gain.gain.setValueAtTime(0.04, this.ctx.currentTime);
      gain.gain.exponentialRampToValueAtTime(0.001, this.ctx.currentTime + 0.04);
      osc.connect(gain);
      gain.connect(this.ctx.destination);
      osc.start();
      osc.stop(this.ctx.currentTime + 0.04);
    } catch (_) {}
  }

  playBeep() {
    if (this.muted) return;
    try {
      this.init();
      if (!this.ctx) return;
      const osc = this.ctx.createOscillator();
      const gain = this.ctx.createGain();
      osc.type = 'triangle';
      osc.frequency.setValueAtTime(880, this.ctx.currentTime);
      osc.frequency.setValueAtTime(1760, this.ctx.currentTime + 0.06);
      gain.gain.setValueAtTime(0.06, this.ctx.currentTime);
      gain.gain.exponentialRampToValueAtTime(0.001, this.ctx.currentTime + 0.15);
      osc.connect(gain);
      gain.connect(this.ctx.destination);
      osc.start();
      osc.stop(this.ctx.currentTime + 0.15);
    } catch (_) {}
  }
}

const sfx = new SoundEffects();

// ============================================================================
// 2. PROCEDURAL 3D CARTRIDGE ASSEMBLY (Three.js WebGL Engine)
// ============================================================================
class Cartridge3DViewer {
  constructor(canvasId) {
    this.canvas = document.getElementById(canvasId);
    if (!this.canvas) return;

    this.scene = null;
    this.camera = null;
    this.renderer = null;
    this.cartridgeGroup = null;
    this.layers = [];
    this.isExploded = false;
    this.wireframeMode = false;
    this.autoRotate = true;

    this.targetRotationY = 0;
    this.targetRotationX = 0;
    this.isDragging = false;
    this.previousMousePosition = { x: 0, y: 0 };

    this.telemetryPitch = document.getElementById('hud-pitch');
    this.telemetryYaw = document.getElementById('hud-yaw');
    this.telemetryFps = document.getElementById('hud-fps');

    this.frameCount = 0;
    this.lastTime = performance.now();

    this.init();
  }

  init() {
    if (typeof THREE === 'undefined') {
      console.warn('Three.js not loaded yet. Retrying...');
      setTimeout(() => this.init(), 200);
      return;
    }

    const width = this.canvas.clientWidth;
    const height = this.canvas.clientHeight;

    // 1. Scene
    this.scene = new THREE.Scene();

    // 2. Camera
    this.camera = new THREE.PerspectiveCamera(40, width / height, 0.1, 100);
    this.camera.position.set(0, 3.2, 7.5);
    this.camera.lookAt(0, 0, 0);

    // 3. Renderer
    this.renderer = new THREE.WebGLRenderer({
      canvas: this.canvas,
      antialias: true,
      alpha: true,
      powerPreference: 'high-performance'
    });
    this.renderer.setSize(width, height);
    this.renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
    this.renderer.shadowMap.enabled = true;
    this.renderer.shadowMap.type = THREE.PCFSoftShadowMap;

    // 4. Lighting
    const ambientLight = new THREE.AmbientLight(0xffffff, 0.7);
    this.scene.add(ambientLight);

    const cyanPoint = new THREE.PointLight(0x00f0ff, 2.8, 15);
    cyanPoint.position.set(3, 4, 3);
    this.scene.add(cyanPoint);

    const amberPoint = new THREE.PointLight(0xff9e3b, 1.8, 15);
    amberPoint.position.set(-3, -2, -2);
    this.scene.add(amberPoint);

    const topDirect = new THREE.DirectionalLight(0xffffff, 1.2);
    topDirect.position.set(0, 8, 4);
    this.scene.add(topDirect);

    // 5. Build Layered Cartridge Assembly
    this.buildAssembly();

    // 6. Event Listeners
    this.setupInteractions();

    // 7. Render Loop
    this.animate();
  }

  buildAssembly() {
    this.cartridgeGroup = new THREE.Group();
    this.scene.add(this.cartridgeGroup);

    // Materials
    const chassisMat = new THREE.MeshStandardMaterial({
      color: 0x141824,
      metalness: 0.85,
      roughness: 0.28
    });

    const heatsinkMat = new THREE.MeshStandardMaterial({
      color: 0x222a3d,
      metalness: 0.9,
      roughness: 0.2
    });

    const goldMat = new THREE.MeshStandardMaterial({
      color: 0xf59e0b,
      metalness: 0.95,
      roughness: 0.15
    });

    const pcbMat = new THREE.MeshStandardMaterial({
      color: 0x064e3b,
      metalness: 0.2,
      roughness: 0.4
    });

    const siliconMat = new THREE.MeshStandardMaterial({
      color: 0x111827,
      metalness: 0.8,
      roughness: 0.3
    });

    const glassMat = new THREE.MeshPhysicalMaterial({
      color: 0x00f0ff,
      transmission: 0.85,
      opacity: 0.5,
      transparent: true,
      roughness: 0.1,
      ior: 1.5
    });

    const ledMat = new THREE.MeshBasicMaterial({
      color: 0x00ff88
    });

    // Layer 1: Base Titanium Chassis (Bottom Shell)
    const baseGeo = new THREE.BoxGeometry(3.6, 0.18, 5.0);
    const baseMesh = new THREE.Mesh(baseGeo, chassisMat);
    baseMesh.userData = { explodeOffset: -1.2, name: 'Chassis Base' };
    this.cartridgeGroup.add(baseMesh);
    this.layers.push(baseMesh);

    // Layer 2: Gold Connector Edge Finger Contacts
    const connectorGroup = new THREE.Group();
    connectorGroup.userData = { explodeOffset: -0.7, name: 'Gold Edge Pins' };
    for (let i = -1.3; i <= 1.3; i += 0.2) {
      const pinGeo = new THREE.BoxGeometry(0.1, 0.04, 0.8);
      const pinMesh = new THREE.Mesh(pinGeo, goldMat);
      pinMesh.position.set(i, 0, 2.2);
      connectorGroup.add(pinMesh);
    }
    this.cartridgeGroup.add(connectorGroup);
    this.layers.push(connectorGroup);

    // Layer 3: Emerald PCB Motherboard Substrate
    const pcbGeo = new THREE.BoxGeometry(3.4, 0.08, 4.6);
    const pcbMesh = new THREE.Mesh(pcbGeo, pcbMat);
    pcbMesh.userData = { explodeOffset: -0.2, name: 'EROFS Motherboard' };
    this.cartridgeGroup.add(pcbMesh);
    this.layers.push(pcbMesh);

    // Layer 4: Static Rust Micro-Supervisor Core Die (PID 1)
    const cpuGroup = new THREE.Group();
    cpuGroup.userData = { explodeOffset: 0.35, name: 'kurogane-init (453 KB)' };
    const cpuGeo = new THREE.BoxGeometry(1.2, 0.12, 1.2);
    const cpuMesh = new THREE.Mesh(cpuGeo, siliconMat);
    cpuGroup.add(cpuMesh);

    // Dual EROFS Flash NAND storage blocks
    const nand1Geo = new THREE.BoxGeometry(0.8, 0.1, 1.1);
    const nand1 = new THREE.Mesh(nand1Geo, siliconMat);
    nand1.position.set(-0.9, 0, -1.0);
    cpuGroup.add(nand1);

    const nand2 = new THREE.Mesh(nand1Geo, siliconMat);
    nand2.position.set(0.9, 0, -1.0);
    cpuGroup.add(nand2);

    // 3 Status Micro LEDs
    for (let i = -0.4; i <= 0.4; i += 0.4) {
      const ledGeo = new THREE.CylinderGeometry(0.04, 0.04, 0.08, 16);
      const led = new THREE.Mesh(ledGeo, ledMat);
      led.position.set(i, 0.07, 1.4);
      cpuGroup.add(led);
    }

    this.cartridgeGroup.add(cpuGroup);
    this.layers.push(cpuGroup);

    // Layer 5: Decoupled Wayland Mediation Proxy Acrylic Shroud
    const shroudGeo = new THREE.BoxGeometry(3.4, 0.08, 4.6);
    const shroudMesh = new THREE.Mesh(shroudGeo, glassMat);
    shroudMesh.userData = { explodeOffset: 0.85, name: 'Wayland Proxy Shroud' };
    this.cartridgeGroup.add(shroudMesh);
    this.layers.push(shroudMesh);

    // Layer 6: Top Anodized Aluminum Heatsink Shell with Cooling Fins
    const topShellGroup = new THREE.Group();
    topShellGroup.userData = { explodeOffset: 1.4, name: 'Top Heatsink Shell' };
    const topPlateGeo = new THREE.BoxGeometry(3.6, 0.14, 5.0);
    const topPlateMesh = new THREE.Mesh(topPlateGeo, heatsinkMat);
    topShellGroup.add(topPlateMesh);

    // Cooling radiator fins
    for (let z = -1.6; z <= 1.6; z += 0.32) {
      const finGeo = new THREE.BoxGeometry(3.0, 0.12, 0.08);
      const finMesh = new THREE.Mesh(finGeo, chassisMat);
      finMesh.position.set(0, 0.12, z);
      topShellGroup.add(finMesh);
    }

    this.cartridgeGroup.add(topShellGroup);
    this.layers.push(topShellGroup);

    // Default angle: 2.5D axonometric / isometric perspective
    this.cartridgeGroup.rotation.x = 0.45;
    this.cartridgeGroup.rotation.y = -0.55;
    this.targetRotationX = 0.45;
    this.targetRotationY = -0.55;
  }

  setupInteractions() {
    window.addEventListener('resize', () => this.onResize());

    // Canvas Mouse & Touch Dragging
    this.canvas.addEventListener('mousedown', (e) => {
      this.isDragging = true;
      this.autoRotate = false;
      this.previousMousePosition = { x: e.clientX, y: e.clientY };
    });

    window.addEventListener('mouseup', () => {
      this.isDragging = false;
    });

    window.addEventListener('mousemove', (e) => {
      if (!this.isDragging) return;
      const deltaX = e.clientX - this.previousMousePosition.x;
      const deltaY = e.clientY - this.previousMousePosition.y;

      this.targetRotationY += deltaX * 0.007;
      this.targetRotationX += deltaY * 0.007;

      // Clamp X tilt
      this.targetRotationX = Math.max(-0.8, Math.min(1.2, this.targetRotationX));

      this.previousMousePosition = { x: e.clientX, y: e.clientY };
    });

    // Touch support
    this.canvas.addEventListener('touchstart', (e) => {
      if (e.touches.length === 1) {
        this.isDragging = true;
        this.autoRotate = false;
        this.previousMousePosition = { x: e.touches[0].clientX, y: e.touches[0].clientY };
      }
    });

    window.addEventListener('touchend', () => {
      this.isDragging = false;
    });

    window.addEventListener('touchmove', (e) => {
      if (!this.isDragging || e.touches.length !== 1) return;
      const deltaX = e.touches[0].clientX - this.previousMousePosition.x;
      const deltaY = e.touches[0].clientY - this.previousMousePosition.y;

      this.targetRotationY += deltaX * 0.007;
      this.targetRotationX += deltaY * 0.007;
      this.targetRotationX = Math.max(-0.8, Math.min(1.2, this.targetRotationX));

      this.previousMousePosition = { x: e.touches[0].clientX, y: e.touches[0].clientY };
    });

    // Explode Button
    const btnExplode = document.getElementById('btn-explode');
    if (btnExplode) {
      btnExplode.addEventListener('click', () => {
        sfx.playClick();
        this.isExploded = !this.isExploded;
        btnExplode.classList.toggle('active', this.isExploded);
        btnExplode.textContent = this.isExploded ? 'Collapse' : 'Explode View';
      });
    }

    // Wireframe Button
    const btnWireframe = document.getElementById('btn-wireframe');
    if (btnWireframe) {
      btnWireframe.addEventListener('click', () => {
        sfx.playClick();
        this.wireframeMode = !this.wireframeMode;
        btnWireframe.classList.toggle('active', this.wireframeMode);
        this.cartridgeGroup.traverse((child) => {
          if (child.isMesh && child.material) {
            child.material.wireframe = this.wireframeMode;
          }
        });
      });
    }

    // Reset View Button
    const btnReset = document.getElementById('btn-reset');
    if (btnReset) {
      btnReset.addEventListener('click', () => {
        sfx.playClick();
        this.autoRotate = true;
        this.targetRotationX = 0.45;
        this.targetRotationY = -0.55;
      });
    }
  }

  onResize() {
    if (!this.canvas || !this.renderer || !this.camera) return;
    const width = this.canvas.clientWidth;
    const height = this.canvas.clientHeight;
    this.camera.aspect = width / height;
    this.camera.updateProjectionMatrix();
    this.renderer.setSize(width, height);
  }

  animate() {
    requestAnimationFrame(() => this.animate());

    // FPS Meter
    this.frameCount++;
    const now = performance.now();
    if (now - this.lastTime >= 1000) {
      if (this.telemetryFps) {
        this.telemetryFps.textContent = `${this.frameCount} FPS`;
      }
      this.frameCount = 0;
      this.lastTime = now;
    }

    // Auto rotate when idle
    if (this.autoRotate) {
      this.targetRotationY += 0.0035;
    }

    // Damped interpolation for rotation
    this.cartridgeGroup.rotation.y += (this.targetRotationY - this.cartridgeGroup.rotation.y) * 0.08;
    this.cartridgeGroup.rotation.x += (this.targetRotationX - this.cartridgeGroup.rotation.x) * 0.08;

    // Exploded View Spring Animation
    this.layers.forEach((layer) => {
      const targetY = this.isExploded ? layer.userData.explodeOffset : 0;
      layer.position.y += (targetY - layer.position.y) * 0.1;
    });

    // Update HUD Telemetry Angles
    if (this.telemetryPitch && this.telemetryYaw) {
      const degPitch = Math.round((this.cartridgeGroup.rotation.x * 180) / Math.PI);
      const degYaw = Math.round(((this.cartridgeGroup.rotation.y % (Math.PI * 2)) * 180) / Math.PI);
      this.telemetryPitch.textContent = `PITCH: ${degPitch}°`;
      this.telemetryYaw.textContent = `YAW: ${degYaw}°`;
    }

    this.renderer.render(this.scene, this.camera);
  }
}

// ============================================================================
// 3. INTERACTIVE COLD BOOT & BENCHMARK SIMULATOR
// ============================================================================
class BootSimulator {
  constructor() {
    this.btnTrigger = document.getElementById('btn-trigger-boot');
    this.laneAlpine = document.getElementById('progress-alpine');
    this.laneArch = document.getElementById('progress-arch');
    this.laneUbuntu = document.getElementById('progress-ubuntu');

    this.timerAlpine = document.getElementById('timer-alpine');
    this.timerArch = document.getElementById('timer-arch');
    this.timerUbuntu = document.getElementById('timer-ubuntu');

    this.phase1 = document.getElementById('phase-kernel');
    this.phase2 = document.getElementById('phase-init');
    this.phase3 = document.getElementById('phase-wayland');
    this.phase4 = document.getElementById('phase-app');

    this.isRunning = false;

    if (this.btnTrigger) {
      this.btnTrigger.addEventListener('click', () => this.runSimulation());
    }
  }

  runSimulation() {
    if (this.isRunning) return;
    this.isRunning = true;
    sfx.playBeep();

    this.btnTrigger.disabled = true;
    this.btnTrigger.textContent = '⚡ BOOT IN PROGRESS...';

    // Reset Progress
    this.laneAlpine.style.width = '0%';
    this.laneArch.style.width = '0%';
    this.laneUbuntu.style.width = '0%';

    this.timerAlpine.textContent = '0.00s';
    this.timerArch.textContent = '0.00s';
    this.timerUbuntu.textContent = '0.00s';

    const startTime = performance.now();

    // Simulation targets in seconds
    const targetAlpine = 2.14;
    const targetArch = 5.63;
    const targetUbuntu = 24.50;

    // Accelerated preview factor (compress 24.5s into ~3.5s of real-time viewing)
    const timeScale = 7.0; 

    const step = () => {
      const elapsedReal = (performance.now() - startTime) / 1000;
      const elapsedSim = elapsedReal * timeScale;

      // Update Alpine
      const alpineCurrent = Math.min(elapsedSim, targetAlpine);
      const alpinePct = (alpineCurrent / targetAlpine) * 100;
      this.laneAlpine.style.width = `${alpinePct}%`;
      this.timerAlpine.textContent = `${alpineCurrent.toFixed(2)}s`;

      // Update Arch
      const archCurrent = Math.min(elapsedSim, targetArch);
      const archPct = (archCurrent / targetArch) * 100;
      this.laneArch.style.width = `${archPct}%`;
      this.timerArch.textContent = `${archCurrent.toFixed(2)}s`;

      // Update Ubuntu
      const ubuntuCurrent = Math.min(elapsedSim, targetUbuntu);
      const ubuntuPct = (ubuntuCurrent / targetUbuntu) * 100;
      this.laneUbuntu.style.width = `${ubuntuPct}%`;
      this.timerUbuntu.textContent = `${ubuntuCurrent.toFixed(2)}s`;

      // Phase highlights
      if (elapsedSim < 0.8) {
        this.highlightPhase(this.phase1);
      } else if (elapsedSim < 1.4) {
        this.highlightPhase(this.phase2);
      } else if (elapsedSim < 3.2) {
        this.highlightPhase(this.phase3);
      } else {
        this.highlightPhase(this.phase4);
      }

      if (ubuntuCurrent < targetUbuntu) {
        requestAnimationFrame(step);
      } else {
        this.isRunning = false;
        this.btnTrigger.disabled = false;
        this.btnTrigger.textContent = '⚡ RE-RUN COLD BOOT RACE';
        sfx.playClick();
      }
    };

    requestAnimationFrame(step);
  }

  highlightPhase(activeEl) {
    [this.phase1, this.phase2, this.phase3, this.phase4].forEach((el) => {
      if (el) el.style.borderColor = 'rgba(255, 255, 255, 0.08)';
    });
    if (activeEl) {
      activeEl.style.borderColor = 'var(--accent-cyan)';
    }
  }
}

// ============================================================================
// 4. INTERACTIVE APPLIANCE RECIPE STUDIO
// ============================================================================
class RecipeStudio {
  constructor() {
    this.distro = 'alpine';
    this.app = 'foot';
    this.storage = 'ephemeral';
    this.sandbox = 'strict';

    this.codeDisplay = document.getElementById('recipe-code');
    this.valSize = document.getElementById('stat-size');
    this.valBoot = document.getElementById('stat-boot');
    this.valRam = document.getElementById('stat-ram');
    this.cliCommand = document.getElementById('studio-cli-cmd');

    this.initButtons();
    this.updatePreview();
  }

  initButtons() {
    const bindGroup = (groupId, propName) => {
      const container = document.getElementById(groupId);
      if (!container) return;
      const btns = container.querySelectorAll('.selector-btn');
      btns.forEach((btn) => {
        btn.addEventListener('click', () => {
          sfx.playClick();
          btns.forEach((b) => b.classList.remove('active'));
          btn.classList.add('active');
          this[propName] = btn.getAttribute('data-val');
          this.updatePreview();
        });
      });
    };

    bindGroup('group-distro', 'distro');
    bindGroup('group-app', 'app');
    bindGroup('group-storage', 'storage');
    bindGroup('group-sandbox', 'sandbox');

    const copyBtn = document.getElementById('btn-copy-recipe');
    if (copyBtn) {
      copyBtn.addEventListener('click', () => {
        sfx.playClick();
        navigator.clipboard.writeText(this.codeDisplay.textContent);
        const original = copyBtn.innerHTML;
        copyBtn.innerHTML = '✓ Copied';
        setTimeout(() => {
          copyBtn.innerHTML = original;
        }, 1800);
      });
    }
  }

  updatePreview() {
    // Determine metrics based on combination
    let sizeMb = 44.8;
    let bootSec = 2.1;
    let ramMb = 58;
    let pkgList = [];
    let commandStr = '';

    if (this.distro === 'alpine') {
      if (this.app === 'foot') {
        sizeMb = 44.6;
        bootSec = 2.1;
        ramMb = 58;
        pkgList = ['foot', 'eudev', 'seatd', 'cage'];
        commandStr = 'cage -s -- foot';
      } else if (this.app === 'mousepad') {
        sizeMb = 44.8;
        bootSec = 2.14;
        ramMb = 57.6;
        pkgList = ['mousepad', 'eudev', 'seatd', 'cage'];
        commandStr = 'cage -s -- mousepad';
      } else if (this.app === 'mpv') {
        sizeMb = 68.2;
        bootSec = 2.4;
        ramMb = 82;
        pkgList = ['mpv', 'alsa-utils', 'eudev', 'seatd', 'cage'];
        commandStr = 'cage -s -- mpv --vo=gpu /data/sample.mp4';
      } else {
        sizeMb = 120.0;
        bootSec = 2.8;
        ramMb = 110;
        pkgList = ['cage', 'seatd', this.app];
        commandStr = `cage -s -- ${this.app}`;
      }
    } else {
      // Arch Linux
      if (this.app === 'foot') {
        sizeMb = 519.2;
        bootSec = 4.5;
        ramMb = 289;
        pkgList = ['foot', 'seatd', 'cage'];
        commandStr = 'cage -s -- foot';
      } else if (this.app === 'chromium') {
        sizeMb = 785.0;
        bootSec = 5.63;
        ramMb = 505;
        pkgList = ['chromium', 'seatd', 'cage'];
        commandStr = 'cage -s -- chromium --ozone-platform=wayland --kiosk https://github.com';
      } else if (this.app === 'vlc') {
        sizeMb = 716.3;
        bootSec = 5.8;
        ramMb = 324;
        pkgList = ['vlc', 'seatd', 'cage', 'qt5-wayland'];
        commandStr = 'cage -s -- vlc --fullscreen';
      } else {
        sizeMb = 650.0;
        bootSec = 5.2;
        ramMb = 310;
        pkgList = ['cage', 'seatd', this.app];
        commandStr = `cage -s -- ${this.app}`;
      }
    }

    // Update telemetry readouts
    if (this.valSize) this.valSize.textContent = `${sizeMb} MB`;
    if (this.valBoot) this.valBoot.textContent = `~${bootSec}s`;
    if (this.valRam) this.valRam.textContent = `${ramMb} MB`;

    // Render Clean YAML
    const yaml = `# Kurogane Appliance Recipe (v2.0 Locked)
name: "${this.app}-${this.distro}"
description: "High-performance immutable ${this.app} appliance"
engine: "${this.distro}"

storage:
  mode: "${this.storage}"
  mountpoint: "/data"
  format: "ext4"
  journal: ${this.storage === 'persistent' ? 'true' : 'false'}

sandbox:
  profile: "${this.sandbox}"
  landlock: ${this.sandbox === 'strict'}
  seccomp_bpf: true
  unshare_mount: true

display:
  backend: "wayland"
  compositor: "cage"
  seat_arbiter: "seatd"
  session_uid: 1000

packages:
${pkgList.map((p) => `  - ${p}`).join('\n')}

entrypoint:
  command: "${commandStr}"
  restart_on_exit: false
`;

    if (this.codeDisplay) {
      this.codeDisplay.textContent = yaml;
    }

    if (this.cliCommand) {
      this.cliCommand.textContent = `./kurogane build recipes/${this.app}-${this.distro}.yaml && ./kurogane run recipes/${this.app}-${this.distro}.yaml`;
    }
  }
}

// ============================================================================
// 5. INTERACTIVE QEMU RETRO-MODERN TERMINAL
// ============================================================================
class QemuTerminal {
  constructor() {
    this.screen = document.getElementById('terminal-screen');
    this.currentTab = 'foot';
    this.scanlinesActive = true;

    this.logs = {
      foot: [
        { ts: '0.000', tag: '[KERNEL]', text: 'Linux 6.12.10-arch1-1 SMP PREEMPT_DYNAMIC x86_64' },
        { ts: '0.120', tag: '[DRM]', text: 'virtio-gpu-pci: 1920x1080@60Hz scanout registered (/dev/dri/card0)' },
        { ts: '0.340', tag: '[EROFS]', text: 'mounted read-only block dev /dev/vda (lz4hc, 4KB blocks, zero-copy)' },
        { ts: '0.450', tag: '[INIT]', text: 'kurogane-init: static micro-supervisor started (PID 1, 453 KB)' },
        { ts: '0.453', tag: '[INIT]', text: 'epoll(7) event core initialized with signalfd(2) [SIGCHLD, SIGTERM]' },
        { ts: '0.510', tag: '[SANDBOX]', text: 'applying zero-allocation Landlock LSM & Seccomp-BPF filters' },
        { ts: '0.512', tag: '[SEATD]', text: 'arbitrating /dev/dri/card0 and /dev/input/* to UID 1000 (no D-Bus)' },
        { ts: '0.820', tag: '[WAYLAND]', text: 'cage: Wayland socket listening on /run/user/1000/wayland-0' },
        { ts: '1.240', tag: '[WORKLOAD]', text: 'foot: client surface attached (PID 42, 60 FPS, 0 tear)' },
        { ts: '2.140', tag: '[STATUS]', text: 'APPLIANCE READY // Cold boot completed in 2.140s // Idle RAM: 58MB', pass: true }
      ],
      chromium: [
        { ts: '0.000', tag: '[KERNEL]', text: 'Linux 6.12.10-arch1-1 SMP PREEMPT_DYNAMIC x86_64' },
        { ts: '0.240', tag: '[EROFS]', text: 'mounted cartridge_chromium_arch.img (785 MB, lz4hc,12)' },
        { ts: '0.360', tag: '[INIT]', text: 'kurogane-init: signalfd epoll reactor engaged' },
        { ts: '0.420', tag: '[SECURITY]', text: 'unshare(CLONE_NEWNS) + pivot_root hermetic jail confirmed' },
        { ts: '0.890', tag: '[SEATD]', text: 'seatd session active on tty1 for user cartilage (UID 1000)' },
        { ts: '1.450', tag: '[WAYLAND]', text: 'cage compositor initialized via virtio-gpu atomic modesetting' },
        { ts: '2.840', tag: '[CHROMIUM]', text: 'OzonePlatformWayland: connected to wayland-0 display server' },
        { ts: '4.100', tag: '[V8]', text: 'Chromium Kiosk viewport attached (1920x1080, hardware accelerated)' },
        { ts: '5.630', tag: '[STATUS]', text: 'KIOSK READY // Cold boot in 5.630s // No mutable state drift', pass: true }
      ],
      tests: [
        { ts: '0.010', tag: '[SUITE]', text: 'Kurogane Systems Verification Harness (Tier-1 Zero-Theater)' },
        { ts: '0.120', tag: '[TEST 01]', text: 'epoll signalfd orphan reaping: 1,000 sub-processes reaped [PASS]', pass: true },
        { ts: '0.280', tag: '[TEST 02]', text: 'zero-allocation pre_exec seccomp rule compile: zero heap allocs [PASS]', pass: true },
        { ts: '0.440', tag: '[TEST 03]', text: 'ext4 transactional persistence: crash replay test passed [PASS]', pass: true },
        { ts: '0.620', tag: '[TEST 04]', text: 'SIGBUS USB-pull simulation: immediate clean hard reboot trapped [PASS]', pass: true },
        { ts: '0.850', tag: '[TEST 05]', text: 'FUSE absence verification: kernel D-state immunity confirmed [PASS]', pass: true },
        { ts: '1.120', tag: '[TEST 06]', text: 'Wayland seatd mediation: unprivileged socket IPC handoff verified [PASS]', pass: true },
        { ts: '1.450', tag: '[STATUS]', text: 'ALL VERIFICATION CRITERIA MET // 100% Deterministic', pass: true }
      ],
      multiboot: [
        { ts: '0.000', tag: '[COMPOSE]', text: './kurogane compose -o build/kurogane_multiboot.img ...' },
        { ts: '0.220', tag: '[GPT]', text: 'generating GPT partition table with protective MBR' },
        { ts: '0.450', tag: '[ESP]', text: 'staging 128 MB FAT32 UEFI partition (systemd-boot + kernel)' },
        { ts: '0.820', tag: '[CART 1]', text: 'injecting raw EROFS block: cartridge_foot_arch.img (519.2 MB)' },
        { ts: '1.450', tag: '[CART 2]', text: 'injecting raw EROFS block: cartridge_chromium_arch.img (785.0 MB)' },
        { ts: '2.100', tag: '[DATA]', text: 'initializing ext4 user storage block with data=journal' },
        { ts: '2.840', tag: '[FLASH]', text: 'multiboot USB disk image ready // Flash with ./kurogane flash', pass: true }
      ]
    };

    this.init();
  }

  init() {
    const tabs = document.querySelectorAll('.term-tab-btn');
    tabs.forEach((tab) => {
      tab.addEventListener('click', () => {
        sfx.playClick();
        tabs.forEach((t) => t.classList.remove('active'));
        tab.classList.add('active');
        this.currentTab = tab.getAttribute('data-tab');
        this.renderLogs();
      });
    });

    const btnScanlines = document.getElementById('btn-toggle-scanlines');
    if (btnScanlines) {
      btnScanlines.addEventListener('click', () => {
        sfx.playClick();
        this.scanlinesActive = !this.scanlinesActive;
        this.screen.classList.toggle('scanlines', this.scanlinesActive);
        btnScanlines.textContent = this.scanlinesActive ? 'CRT: ON' : 'CRT: OFF';
      });
    }

    this.renderLogs();
  }

  renderLogs() {
    if (!this.screen) return;
    this.screen.innerHTML = '';
    const lines = this.logs[this.currentTab] || [];

    lines.forEach((line, index) => {
      setTimeout(() => {
        const div = document.createElement('div');
        div.className = 'log-line';
        div.innerHTML = `
          <span class="log-ts">[${line.ts}]</span>
          <span class="log-tag">${line.tag}</span>
          <span class="${line.pass ? 'log-pass' : ''}">${line.text}</span>
        `;
        this.screen.appendChild(div);
        this.screen.scrollTop = this.screen.scrollHeight;
      }, index * 80);
    });
  }
}

// ============================================================================
// 6. APPLIANCE GALLERY & LIGHTBOX
// ============================================================================
class GalleryLightbox {
  constructor() {
    this.overlay = document.getElementById('modal-overlay');
    this.modalImg = document.getElementById('modal-img');
    this.modalTitle = document.getElementById('modal-title');
    this.modalDesc = document.getElementById('modal-desc');
    this.closeBtn = document.getElementById('modal-close');

    if (this.closeBtn && this.overlay) {
      this.closeBtn.addEventListener('click', () => this.close());
      this.overlay.addEventListener('click', (e) => {
        if (e.target === this.overlay) this.close();
      });
    }

    const cards = document.querySelectorAll('.gallery-card');
    cards.forEach((card) => {
      card.addEventListener('click', () => {
        sfx.playClick();
        const img = card.querySelector('.gallery-img');
        const title = card.querySelector('.gallery-name');
        const badge = card.querySelector('.gallery-badge');
        if (img && title) {
          this.open(img.src, title.textContent, badge ? badge.textContent : '');
        }
      });
    });
  }

  open(src, title, badge) {
    if (!this.overlay) return;
    this.modalImg.src = src;
    this.modalTitle.textContent = title;
    this.modalDesc.textContent = `High-resolution appliance runtime verification capture under QEMU virtio-gpu (${badge}).`;
    this.overlay.classList.add('active');
  }

  close() {
    if (!this.overlay) return;
    this.overlay.classList.remove('active');
  }
}

// ============================================================================
// 7. INITIALIZATION ON DOM READY
// ============================================================================
document.addEventListener('DOMContentLoaded', () => {
  // Global Sound Toggle
  const btnAudioToggle = document.getElementById('btn-audio-toggle');
  if (btnAudioToggle) {
    btnAudioToggle.addEventListener('click', () => {
      const isMuted = sfx.toggleMute();
      btnAudioToggle.innerHTML = isMuted
        ? '<svg width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path d="M11 5L6 9H2v6h4l5 4V5z"/><line x1="23" y1="9" x2="17" y2="15"/><line x1="17" y1="9" x2="23" y2="15"/></svg>'
        : '<svg width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path d="M11 5L6 9H2v6h4l5 4V5z"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14M15.54 8.46a5 5 0 0 1 0 7.07"/></svg>';
      sfx.playClick();
    });
  }

  // Copy Buttons
  document.querySelectorAll('.btn-copy-action').forEach((btn) => {
    btn.addEventListener('click', () => {
      const targetSelector = btn.getAttribute('data-target');
      const targetEl = document.querySelector(targetSelector);
      if (targetEl) {
        sfx.playClick();
        navigator.clipboard.writeText(targetEl.textContent.trim());
        const originalText = btn.innerHTML;
        btn.innerHTML = '✓ Copied';
        setTimeout(() => {
          btn.innerHTML = originalText;
        }, 1800);
      }
    });
  });

  // Initialize Subsystems
  new Cartridge3DViewer('canvas-3d');
  new BootSimulator();
  new RecipeStudio();
  new QemuTerminal();
  new GalleryLightbox();
});
