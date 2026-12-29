import { EventEmitter } from 'node:events';

export class FakeAutoUpdater extends EventEmitter {
  constructor() {
    super();
    this.autoDownload = true;
    this.autoInstallOnAppQuit = true;
    this.allowDowngrade = false;
    this.allowPrerelease = false;
    this.forceDevUpdateConfig = false;
    this._channel = null;
    this.channelSets = [];
    this.feedCalls = [];
    this.checkCalls = 0;
    this.downloadCalls = 0;
    this.quitCalls = [];
    this.onCheck = async () => null;
    this.onDownload = async () => [];
    this.onQuitAndInstall = null;
  }

  get channel() {
    return this._channel;
  }

  set channel(value) {
    this.channelSets.push(value);
    this._channel = value;
    // Mimic electron-updater's real setter side effect (flips allowDowngrade = true).
    this.allowDowngrade = true;
  }

  setFeedURL(options) {
    this.feedCalls.push(options);
  }

  async checkForUpdates() {
    this.checkCalls += 1;
    return this.onCheck(this.checkCalls);
  }

  async downloadUpdate() {
    this.downloadCalls += 1;
    return this.onDownload(this.downloadCalls);
  }

  quitAndInstall(isSilent, isForceRunAfter) {
    this.quitCalls.push([isSilent, isForceRunAfter]);
    if (this.onQuitAndInstall) {
      this.onQuitAndInstall(isSilent, isForceRunAfter);
    }
  }
}
